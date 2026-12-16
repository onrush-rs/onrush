//! # onrush-test
//!
//! Request testing for rush apps the way a **browser** exercises them — rush's
//! answer to Phoenix's `ConnTest`.
//!
//! Testing an HTML app through raw `tower::ServiceExt::oneshot` means hand-rolling,
//! in every project, the three things a browser does for free: carrying cookies
//! between requests, digging the CSRF token out of rendered HTML, and url-encoding
//! form bodies. [`TestClient`] does all three:
//!
//! - **Cookie jar** — every `Set-Cookie` a response sends is parsed, stored, and
//!   sent back on later requests (deletions via `Max-Age=0`/an emptied value are
//!   honored), so signed sessions, flash messages, and login state just work.
//! - **CSRF auto-injection** — [`post_form`](TestClient::post_form) and
//!   [`submit`](TestClient::submit) inject a valid `_csrf_token` field. If the
//!   client has no token yet it first `GET`s the submit target (falling back to
//!   `/`) and scrapes the token from the response — both the layout/live-mount
//!   `data-rush-csrf="…"` attribute and the form builder's
//!   `name="_csrf_token"` hidden input are understood, in any attribute order.
//!   The token is cached per session and refreshed whenever the server replaces
//!   the session cookie (e.g. after a login `cycle()`).
//! - **Form conventions** — [`submit`](TestClient::submit) speaks the `_method`
//!   override convention, so `client.submit("delete", "/posts/1", &[])` does what
//!   the rendered delete-form does. [`post_multipart`](TestClient::post_multipart)
//!   submits a `multipart/form-data` upload form — text fields plus
//!   `(field, filename, content_type, bytes)` files — with the same CSRF
//!   auto-injection. [`post_json`](TestClient::post_json) covers the
//!   `api_pipeline`, sending the token in the `X-CSRF-Token` header when (and
//!   only when) the client carries a session cookie.
//! - **Session priming** — [`log_in`](TestClient::log_in) puts a signed
//!   already-logged-in session cookie in the jar, and
//!   [`prime_session`](TestClient::prime_session) does the same for arbitrary
//!   session state — so a suite gated behind auth doesn't replay the register
//!   form before every test. [`new_browser`](TestClient::new_browser) gives a second browser on the same
//!   app, [`log_in_new`](TestClient::log_in_new) creates a user row (with its role) and signs in
//!   as it, and [`actor_of`](TestClient::actor_of) gives repo-level code an actor with its
//!   roles resolved.
//! - **MCP over OAuth** — [`mcp_oauth`](TestClient::mcp_oauth) runs the real flow of the
//!   built-in OAuth server (the `mcp` feature, on by default) with an enrolled client and
//!   returns a bearer token. [`mcp_token`](TestClient::mcp_token) is the short form for an app
//!   that allows dynamic registration.
//!   [`mcp_call`](TestClient::mcp_call) calls a tool with it.
//! - **A database for each test** — [`test_config`] follows `TEST_DATABASE_URL`: in-memory
//!   SQLite, or a fresh PostgreSQL database that drops with the app.
//!
//! Every request returns a [`TestResponse`] with chainable assertions that panic
//! with the method, path, status, and a body excerpt — so a failing test tells
//! you *what the server said*, not just `assertion failed: left == right`.
//!
//! ## Example
//!
//! A complete create flow — visit nothing, just submit; the client establishes the
//! session, finds the token, and follows the redirect:
//!
//! ```
//! use axum::Router;
//! use axum::middleware::from_fn_with_state;
//! use axum::response::{Html, Redirect};
//! use axum::routing::{get, post};
//! use onrush_test::TestClient;
//! use onrush_web::middleware::browser_pipeline;
//! use onrush_web::{AppState, Params, Session};
//!
//! // A miniature app: a form page, a create action, a show page.
//! async fn form(session: Session) -> Html<String> {
//!     Html(format!(
//!         r#"<form action="/posts" method="post">
//!              <input type="hidden" name="_csrf_token" value="{}">
//!            </form>"#,
//!         session.csrf_token()
//!     ))
//! }
//! async fn create(params: Params) -> Redirect {
//!     assert_eq!(params.0["title"], "Hello");
//!     Redirect::to("/posts/1")
//! }
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() {
//! let repo = onrush_orm::Repo::builder().connect("sqlite::memory:").await.unwrap();
//! let state = AppState::new(&onrush_core::Config::for_test(), repo, onrush_pubsub::PubSub::new());
//! let router: Router<AppState> = Router::new()
//!     .route("/", get(form))
//!     .route("/posts", post(create))
//!     .route("/posts/1", get(|| async { "the post" }))
//!     .layer(from_fn_with_state(state.clone(), browser_pipeline));
//!
//! let client = TestClient::new(router, state);
//!
//! // One call: session established, CSRF token scraped and injected, form encoded.
//! let resp = client.post_form("/posts", &[("title", "Hello")]).await;
//! resp.assert_redirect("/posts/1");
//!
//! // The jar carried the session along; follow the redirect like a browser would.
//! client.follow_redirect(&resp).await.assert_ok().assert_text_contains("the post");
//! # }
//! ```

mod queries;
pub use queries::{assert_queries, count_queries};

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[cfg(feature = "mcp")]
pub mod mcp;

mod browser;
pub mod database;
pub use browser::BrowserServer;
pub use database::{TestDatabase, postgres_test_config, test_config};

pub mod change_log;
pub use change_log::{ChangeLog, Emitted};

pub mod fixtures;
pub use fixtures::{AppStateBuilder, ScratchDir, app_state, unique_temp_dir};

pub mod sample;
pub use sample::{create_sample, sample_params, try_create_sample};

pub mod paths;
pub use paths::{assert_paths_reachable, assert_templates_link_to_known_paths};

use axum::Router;
use axum::body::Body;
use axum::http::header::HeaderMap;
use axum::http::{Request, StatusCode, header};
use onrush_view::form::{CSRF_FIELD, METHOD_FIELD};
use onrush_web::session::cookie_name;
use onrush_web::{AppState, Session};
use tower::ServiceExt;

// ---------------------------------------------------------------------------
// TestClient
// ---------------------------------------------------------------------------

/// A browser-like client driving a rush app entirely in memory.
///
/// Each request goes through `tower::ServiceExt::oneshot` against the stateful
/// router you built — the same code path a real request takes, pipelines and all.
/// Between requests the client persists cookies and remembers the session's CSRF
/// token, so multi-step flows (log in, then act; create, then delete) read like
/// the user story they test.
///
/// **Parallel requests.** Requests take `&self`, so one client can serve several tasks at once.
/// `clone()` is the same browser: the clone shares the cookie jar and the CSRF token, so a login
/// in one handle shows in the others. Use it to send requests from `tokio::spawn`ed tasks or a
/// `join!` (a race between two writers). Parallel clones of a fresh client make one session:
/// the first form submission fetches the CSRF token, and the others wait for it. A response that
/// replaces the session (a login) replaces it for every clone, so log in before the tasks start.
/// For a second person with a session of their own, call [`new_browser`](Self::new_browser): it
/// has an empty jar.
#[derive(Clone)]
pub struct TestClient {
    router: Router,
    jar: Arc<Mutex<Jar>>,
    /// Held while a request fetches a page for a session and its CSRF token. Clones share it, so
    /// parallel clones of a fresh client make one session, not one each (a token of one session
    /// with the cookie of another is a `403`).
    token_fetch: Arc<tokio::sync::Mutex<()>>,
    /// The app's signing secret, captured from `AppState` at construction — what
    /// [`log_in`](Self::log_in)/[`prime_session`](Self::prime_session) sign cookies
    /// with. `None` when the client wraps a non-`AppState` state (the helpers then
    /// panic with directions instead of forging a cookie the pipeline would reject).
    secret: Option<String>,
    /// The session cookie **name** this client reads/writes —
    /// [`onrush_web::session::cookie_name`] applied to the wrapped state's
    /// `AppState::hardened_cookies()` (`false`, i.e. the unprefixed name, for a
    /// non-`AppState` state — there is no hardening concept to read there, and
    /// nothing else that touches cookies works without `AppState` either). Captured
    /// once at construction, same as `secret`: a hand-picked constant here would
    /// silently drift from whatever name a `Production`-configured app's pipeline
    /// actually issues (`__Host-_rush_session`), making every cookie the harness
    /// reads or writes a no-op against the real router instead of a loud failure.
    session_cookie: &'static str,
    /// The app state, when the client was built with the framework's `AppState`. It gives
    /// [`log_in_new`](Self::log_in_new), [`actor_of`](Self::actor_of) and
    /// [`new_browser`](Self::new_browser) their repo.
    state: Option<AppState>,
    /// The `Host` header sent when a request names none. Default `localhost`, so a
    /// development-gated tool (the admin) sees the loopback Host of a developer machine.
    host: String,
}

/// The default `Host` of a [`TestClient`].
const DEFAULT_HOST: &str = "localhost";

/// The client's mutable state — cookies plus the cached CSRF token — kept behind
/// a mutex so requests take `&self` (share a client across helpers without `mut`).
#[derive(Default)]
struct Jar {
    cookies: BTreeMap<String, String>,
    csrf_token: Option<String>,
}

impl TestClient {
    /// Wrap an app router and its state into a ready-to-drive client.
    ///
    /// Takes the `Router<S>` *before* `with_state` (the shape `build_router`-style
    /// functions return) and applies the state internally.
    pub fn new<S>(router: Router<S>, state: S) -> Self
    where
        S: Clone + Send + Sync + 'static,
    {
        // `new` stays generic so any router is testable, but the session-priming
        // helpers must sign cookies with the *same* secret the pipeline verifies.
        // When the state is the framework's `AppState` (the shape every rush app
        // builds), capture its secret now — a downcast rather than a trait bound,
        // so plain-state clients keep working without one.
        let app_state = (&state as &dyn std::any::Any).downcast_ref::<AppState>();
        let secret = app_state.map(|s| s.secret().to_string());
        let session_cookie = cookie_name(app_state.is_some_and(AppState::hardened_cookies));
        let kept = app_state.cloned();
        TestClient {
            router: router.with_state(state),
            jar: Arc::new(Mutex::new(Jar::default())),
            token_fetch: Arc::default(),
            secret,
            session_cookie,
            state: kept,
            host: DEFAULT_HOST.to_string(),
        }
    }

    /// Drive the fully constructed router returned by `Onrush::final_router`.
    /// Keep its AppState so cookie priming uses the same signing key and name.
    pub fn from_final(router: Router, state: AppState) -> Self {
        Self {
            router,
            jar: Arc::new(Mutex::new(Jar::default())),
            token_fetch: Arc::default(),
            secret: Some(state.secret().to_owned()),
            session_cookie: cookie_name(state.hardened_cookies()),
            state: Some(state),
            host: DEFAULT_HOST.to_string(),
        }
    }

    /// Send this `Host` header on every request that does not set one itself.
    ///
    /// The default is `localhost`, the loopback name of a developer machine. Development tools
    /// (the admin, the introspection server) refuse any other Host unless the app allows it
    /// with `DevHosts`. Change it to test that refusal, or an app that serves a named host.
    /// A request with its own `host` header (`request(.., &[("host", ..)], ..)`) keeps it.
    #[must_use]
    pub fn with_host(mut self, host: impl Into<String>) -> Self {
        self.host = host.into();
        self
    }

    /// A second browser on the same app: the same router and database, and an **empty** cookie
    /// jar. It is not a copy of this client: it has no session, no login and no CSRF token, so
    /// it is anonymous until you sign it in. (Before 0.34 this method was called `fork`.)
    ///
    /// Use it to be two people in one test (a manager and a cashier). Sign each one in on its
    /// own, for example with [`log_in_new`](Self::log_in_new).
    ///
    /// ```ignore
    /// let manager = client.new_browser();
    /// manager.log_in_new(Changeset::<User>::new().put(User::EMAIL, "m@x.test").put(User::ROLE, "manager")).await;
    /// ```
    #[must_use]
    pub fn new_browser(&self) -> TestClient {
        TestClient {
            router: self.router.clone(),
            jar: Arc::new(Mutex::new(Jar::default())),
            token_fetch: Arc::default(),
            secret: self.secret.clone(),
            session_cookie: self.session_cookie,
            state: self.state.clone(),
            host: self.host.clone(),
        }
    }

    /// Create a user row, then sign this client in as it. Returns the row.
    ///
    /// This is the one-line setup for a test of roles. The row is created as the system
    /// (`Repo::create_with`), so the changeset may `put` a `readonly` or `private` column such
    /// as the role or the password hash. The login is primed ([`log_in`](Self::log_in)): no
    /// password is checked, and the app resolves the roles itself on every request
    /// (`Repo::builder().claims_from::<User>(..)` reads them from this row).
    ///
    /// ```ignore
    /// let manager = client.new_browser();
    /// let boss = manager
    ///     .log_in_new(Changeset::<User>::new().put(User::EMAIL, "boss@x.test").put(User::ROLE, "manager"))
    ///     .await;
    /// ```
    ///
    /// Panics unless the client was built with the framework's [`AppState`], or when the
    /// row is invalid (the message names the validation errors).
    pub async fn log_in_new<R: onrush_orm::Resource + serde::Serialize>(
        &self,
        changeset: onrush_orm::Changeset<R>,
    ) -> R {
        let state = self.require_state("log_in_new");
        let row = state
            .repo()
            .create_with(changeset)
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "onrush-test: log_in_new could not create the {} row: {e:?}",
                    std::any::type_name::<R>()
                )
            });
        // A resource has no typed key getter, but every derived one serializes its `id`.
        let id: onrush_core::AnyId = match serde_json::to_value(&row) {
            Ok(serde_json::Value::String(id)) => id.parse().ok(),
            Ok(serde_json::Value::Object(map)) => match map.get("id") {
                Some(serde_json::Value::String(id)) => id.parse().ok(),
                Some(serde_json::Value::Number(id)) => id.as_i64().map(onrush_core::AnyId::Int),
                _ => None,
            },
            _ => None,
        }
        .unwrap_or_else(|| panic!("onrush-test: log_in_new could not read the `id` of the row"));
        self.log_in(id);
        row
    }

    /// The actor for `user_id` with its roles resolved, as the edges resolve it.
    ///
    /// `Actor::user(id)` has no roles. A rule such as `actor.has_role("manager")` refuses it
    /// (or is a 500). Use this to run repo-level code as a user:
    /// `repo.as_actor(client.actor_of(id).await)`.
    pub async fn actor_of(&self, user_id: impl Into<onrush_core::AnyId>) -> onrush_core::Actor {
        let state = self.require_state("actor_of");
        let actor = onrush_core::Actor::user(user_id.into());
        state
            .repo()
            .resolve_actor(actor)
            .await
            .unwrap_or_else(|e| panic!("onrush-test: actor_of could not resolve the roles: {e:?}"))
    }

    /// The app state that this client wraps: the repo, the clock, the zone and the managed values.
    ///
    /// # Panics
    ///
    /// Panics when the client was not built over an `AppState` (see [`from_final`](Self::from_final)).
    pub fn state(&self) -> &AppState {
        self.require_state("state")
    }

    /// The clock of the app. Every managed timestamp, `state.today()` and the job schedule read
    /// it. The clock follows the system until [`set_time`](Self::set_time) or
    /// [`advance`](Self::advance) moves it.
    pub fn clock(&self) -> onrush_core::Clock {
        self.require_state("clock").clock()
    }

    /// Freeze the clock of the app at `epoch_secs` (Unix seconds). A write after this stamps that
    /// time: back-date a sale, then ask for the report of "yesterday".
    ///
    /// Sessions, signed tokens and rate limits keep the system clock on purpose (see
    /// [`onrush_core::clock`]).
    ///
    /// ```ignore
    /// let yesterday = client.state().today().range().start - 3600;
    /// client.set_time(yesterday);
    /// client.post_form("/sales", &[("total", "10.00")]).await.assert_status(303);
    /// client.advance(86_400);
    /// ```
    ///
    /// # Panics
    ///
    /// Panics when the app booted with a clock that cannot be set: use `Config::for_test()`.
    pub fn set_time(&self, epoch_secs: i64) {
        self.clock().set(epoch_secs);
    }

    /// Move the clock of the app forward by `secs` (back for a negative number).
    ///
    /// # Panics
    ///
    /// Panics when the app booted with a clock that cannot be set.
    pub fn advance(&self, secs: i64) {
        self.clock().advance(secs);
    }

    fn require_state(&self, what: &str) -> &AppState {
        self.state.as_ref().unwrap_or_else(|| {
            panic!(
                "onrush-test: {what} needs the app's `AppState`, captured only when the client \
                 is built with `TestClient::from_final` or `TestClient::new` over an `AppState`."
            )
        })
    }

    /// Prime the client as a browser that is already logged in as `user_id` — the
    /// shortcut for suites that would otherwise replay a register/login form (or
    /// hand-forge a signed cookie) before every assertion. Writes the same session
    /// key `session.log_in(…)` (onrush-auth) writes. An `i64` login is seen by `RequireUser`,
    /// `CurrentUser<U>`, `current_user_id_as::<i64>()` and both `actor_from_session_checked` and
    /// `actor_from_session_unchecked`; a `Uuid` login is seen by `RequireUser<Uuid>`,
    /// `CurrentUser<U>` over a `Uuid`-keyed `U`, `current_user_id_as::<Uuid>()` and both
    /// `actor_from_session_*` functions (but not by `current_user_id_as::<i64>()`, which fails closed).
    ///
    /// This primes *state*, not the login flow: no session cycling, no rate
    /// limiting, no credentials checked. Test those through the real endpoints.
    pub fn log_in(&self, user_id: impl Into<onrush_core::AnyId>) {
        let user_id = user_id.into();
        self.prime_session(|session| session.put_user_id(user_id));
    }

    /// Prime arbitrary session state — the general form of [`log_in`](Self::log_in).
    /// The closure receives the [`Session`] the client currently carries (verified
    /// from the jar; empty if none); whatever it `put`s is signed into the cookie
    /// jar, as if a previous request had legitimately stored it.
    ///
    /// Starting from the *current* session means priming merges with state the
    /// server already set — the CSRF token in particular — instead of silently
    /// discarding it mid-test.
    ///
    /// Panics unless the client was built with the framework's [`AppState`]: the
    /// cookie must be signed with the secret the pipeline verifies, and that is
    /// where it lives.
    pub fn prime_session(&self, prime: impl FnOnce(&Session)) {
        let Some(secret) = self.secret.as_deref() else {
            panic!(
                "onrush-test: log_in/prime_session forge a *signed* session cookie, which \
                 needs the app's secret — captured only when `TestClient::new` is given the \
                 framework's `AppState`. Construct the client with the `AppState` your \
                 router uses, or establish the session through a real route instead."
            );
        };
        let mut jar = self.jar.lock().unwrap();
        let session = match jar.cookies.get(self.session_cookie) {
            Some(cookie) => Session::verify(cookie, secret),
            None => Session::empty(),
        };
        prime(&session);
        jar.cookies
            .insert(self.session_cookie.to_string(), session.sign(secret));
        // The cached CSRF token belongs to the pre-priming session; keep it only if
        // the primed session still vouches for it (it does, unless the closure
        // cleared or cycled) — otherwise the next form submission would carry a
        // token the server rejects instead of re-scraping a fresh one.
        if let Some(token) = jar.csrf_token.clone()
            && !session.verify_csrf(&token)
        {
            jar.csrf_token = None;
        }
    }

    /// `GET` a path, carrying the cookie jar.
    pub async fn get(&self, path: &str) -> TestResponse {
        self.perform("GET", path, &[], Body::empty()).await
    }

    /// `POST` a url-encoded form, like submitting a rendered `<form method="post">`.
    ///
    /// A valid `_csrf_token` field is injected automatically (see the
    /// [crate docs](crate) for how the token is obtained). Pass an explicit
    /// `("_csrf_token", …)` pair to override it — e.g. to test the 403 path.
    pub async fn post_form(&self, path: &str, fields: &[(&str, &str)]) -> TestResponse {
        self.submit("post", path, fields).await
    }

    /// [`post_form`](Self::post_form) for any collection of pairs: owned `String`s, a `Vec`, a
    /// map's iterator. No `&[(&str, &str)]` shim is needed.
    ///
    /// ```ignore
    /// let fields = vec![("title".to_string(), format!("Post {n}"))];
    /// client.post_fields("/posts", fields).await.assert_status(303);
    /// ```
    ///
    /// `post_form` keeps the slice shape because an empty `&[]` cannot infer its pair type
    /// in a generic parameter.
    pub async fn post_fields<I>(&self, path: &str, fields: I) -> TestResponse
    where
        I: IntoIterator,
        I::Item: FormPair,
    {
        let owned = owned_pairs(fields);
        let refs: Vec<(&str, &str)> = owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        self.submit("post", path, &refs).await
    }

    /// Submit a form using the `_method` override convention, the way rush's
    /// `Form::method("delete")` renders it: the request goes out as a `POST`
    /// carrying a hidden `_method=PUT|PATCH|DELETE` field (plus the CSRF token).
    ///
    /// `method` is one of `"post"`, `"put"`, `"patch"`, `"delete"`
    /// (case-insensitive); anything else panics — use [`request`](Self::request)
    /// for arbitrary verbs.
    pub async fn submit(&self, method: &str, path: &str, fields: &[(&str, &str)]) -> TestResponse {
        self.submit_with_headers(method, path, fields, &[]).await
    }

    /// [`submit`](Self::submit) with extra request headers — how [`htmx`](Self::htmx)
    /// adds `HX-Request` without duplicating the CSRF/`_method` injection that makes
    /// `submit` worth having.
    async fn submit_with_headers(
        &self,
        method: &str,
        path: &str,
        fields: &[(&str, &str)],
        extra: &[(String, String)],
    ) -> TestResponse {
        let verb = method.to_ascii_lowercase();
        let override_value = match verb.as_str() {
            "post" => None,
            "put" | "patch" | "delete" => Some(verb.to_ascii_uppercase()),
            other => panic!(
                "onrush-test: submit() drives HTML forms, which reach the server as POST \
                 (optionally with a `_method` override); use \"post\", \"put\", \"patch\" or \
                 \"delete\", not {other:?}. For arbitrary verbs use `request()`."
            ),
        };

        let mut pairs: Vec<(String, String)> = fields
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        if let Some(value) = override_value
            && !pairs.iter().any(|(k, _)| k == METHOD_FIELD)
        {
            pairs.push((METHOD_FIELD.to_string(), value));
        }
        if !pairs.iter().any(|(k, _)| k == CSRF_FIELD) {
            let token = self.ensure_csrf_token(path).await;
            pairs.push((CSRF_FIELD.to_string(), token));
        }

        let body = serde_urlencoded::to_string(&pairs).expect("form fields are url-encodable");
        let mut headers = vec![(
            header::CONTENT_TYPE.to_string(),
            "application/x-www-form-urlencoded".to_string(),
        )];
        headers.extend_from_slice(extra);
        self.perform("POST", path, &headers, Body::from(body)).await
    }

    /// `POST` a `multipart/form-data` body, like submitting a rendered upload form
    /// (`Form` + `Field::file`). Text fields come first, then the files, each given
    /// as `(field, filename, content_type, bytes)`:
    ///
    /// ```ignore
    /// let resp = client
    ///     .post_multipart(
    ///         "/posts",
    ///         &[("title", "Hello")],
    ///         &[("avatar", "cat.png", "image/png", b"\x89PNG\r\n\x1a\n...")],
    ///     )
    ///     .await;
    /// ```
    ///
    /// A valid `_csrf_token` text field is injected automatically, exactly like
    /// [`post_form`](Self::post_form); pass an explicit `("_csrf_token", …)` pair
    /// to override it (e.g. to test the 403 path). A `_method` override field can
    /// be passed the same way to drive a multipart edit form.
    pub async fn post_multipart(
        &self,
        path: &str,
        fields: &[(&str, &str)],
        files: &[(&str, &str, &str, &[u8])],
    ) -> TestResponse {
        let mut pairs: Vec<(String, String)> = fields
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        if !pairs.iter().any(|(k, _)| k == CSRF_FIELD) {
            let token = self.ensure_csrf_token(path).await;
            pairs.push((CSRF_FIELD.to_string(), token));
        }

        let boundary = unique_boundary();
        let body = encode_multipart(&boundary, &pairs, files);
        let headers = [(
            header::CONTENT_TYPE.to_string(),
            format!("multipart/form-data; boundary={boundary}"),
        )];
        self.perform("POST", path, &headers, Body::from(body)).await
    }

    /// `POST` a JSON body, for endpoints behind the `api_pipeline`.
    ///
    /// The API pipeline demands a CSRF token only for requests that carry a session
    /// cookie (ambient cookie auth — the case CSRF protects). This method mirrors
    /// that: a cookie-less client sends plain JSON, while a client with a session
    /// sends the token in the `X-CSRF-Token` header, obtained the same way
    /// [`post_form`](Self::post_form) obtains it.
    pub async fn post_json(&self, path: &str, body: &serde_json::Value) -> TestResponse {
        self.post_json_with_headers(path, body, &[]).await
    }

    /// Like [`post_json`](Self::post_json), with extra request headers.
    ///
    /// Use it for an `Idempotency-Key` or an `Authorization` header. The content type and the
    /// CSRF token (for a client with a session) are added for you. A header that you pass wins
    /// over one of the same name that the client would add.
    ///
    /// ```ignore
    /// let key = [("idempotency-key", "k-1")];
    /// client.post_json_with_headers("/api/orders", &body, &key).await.assert_status(201);
    /// ```
    pub async fn post_json_with_headers(
        &self,
        path: &str,
        body: &serde_json::Value,
        extra: &[(&str, &str)],
    ) -> TestResponse {
        let mut headers = vec![(
            header::CONTENT_TYPE.to_string(),
            "application/json".to_string(),
        )];
        let has_session = self
            .jar
            .lock()
            .unwrap()
            .cookies
            .contains_key(self.session_cookie);
        if has_session {
            let token = self.ensure_csrf_token(path).await;
            headers.push(("x-csrf-token".to_string(), token));
        }
        for (name, value) in extra {
            headers.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
            headers.push(((*name).to_string(), (*value).to_string()));
        }
        self.perform("POST", path, &headers, Body::from(body.to_string()))
            .await
    }

    /// The escape hatch: an arbitrary request with explicit headers and body.
    ///
    /// The cookie jar still applies (cookies are sent and captured), but nothing is
    /// injected — no CSRF token, no content type — so this is the way to test the
    /// rejection paths the convenience methods deliberately avoid.
    pub async fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: impl Into<Vec<u8>>,
    ) -> TestResponse {
        let headers: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        self.perform(method, path, &headers, Body::from(body.into()))
            .await
    }

    /// `GET` the `Location` a redirect response points at, like a browser following
    /// it. Panics (with full context) if `resp` isn't a redirect.
    pub async fn follow_redirect(&self, resp: &TestResponse) -> TestResponse {
        let Some(target) = resp.redirect_target() else {
            panic!(
                "follow_redirect failed: {} is not a redirect; body: {}",
                resp.describe(),
                resp.excerpt()
            );
        };
        // Tolerate absolute URLs by requesting just the path-and-query part.
        let target = match target.split_once("://") {
            Some((_, rest)) => rest.find('/').map_or("/", |i| &rest[i..]),
            None => target,
        };
        let target = target.to_string();
        self.get(&target).await
    }

    /// Drive requests the way **htmx** does — carrying `HX-Request: true`, so the
    /// route takes its htmx path.
    ///
    /// Without this, a test hits the full-page branch of every htmx-aware helper,
    /// so a fragment route looks like it works while the thing being tested
    /// (`page_template`'s partial convention, an `HX-Redirect`, a `htmx_only`
    /// guard) is never exercised.
    ///
    /// ```ignore
    /// // The same route, both ways.
    /// client.htmx().get("/posts").await.assert_ok().assert_fragment();
    /// client.get("/posts").await.assert_ok().assert_full_page();
    /// ```
    ///
    /// Everything the plain client does still applies — cookies, CSRF injection,
    /// the `_method` override — so `client.htmx().submit("delete", …)` is a real
    /// htmx form submission, not a hand-built request.
    pub fn htmx(&self) -> HtmxTestClient<'_> {
        HtmxTestClient {
            client: self,
            headers: vec![("hx-request".to_string(), "true".to_string())],
        }
    }

    /// A cookie currently in the jar, by name (e.g. to assert a session exists).
    pub fn cookie(&self, name: &str) -> Option<String> {
        self.jar.lock().unwrap().cookies.get(name).cloned()
    }

    /// The CSRF token the client has cached for the current session, if any —
    /// handy for hand-built [`request`](Self::request)s that need to carry it.
    pub fn csrf_token(&self) -> Option<String> {
        self.jar.lock().unwrap().csrf_token.clone()
    }

    /// Return the cached CSRF token, establishing a session and scraping a token
    /// first if needed. Pages are tried in the order a browser-borne form would
    /// exist: the submit target itself, then the resources-convention form page
    /// (`{target}/new` — where `Form` renders for a create), then `/`.
    async fn ensure_csrf_token(&self, target: &str) -> String {
        let needs_fetch = || {
            let jar = self.jar.lock().unwrap();
            !jar.cookies.contains_key(self.session_cookie) || jar.csrf_token.is_none()
        };
        // One fetch at a time: a clone that waited here finds the session of the first one.
        let _fetching = self.token_fetch.lock().await;
        if needs_fetch() {
            let form_page = format!("{}/new", target.trim_end_matches('/'));
            let mut candidates = vec![target.to_string()];
            if target != form_page && !target.ends_with("/new") {
                candidates.push(form_page);
            }
            if target != "/" {
                candidates.push("/".to_string());
            }
            for path in candidates {
                let _ = self.get(&path).await;
                if self.csrf_token().is_some() {
                    break;
                }
            }
        }
        match self.csrf_token() {
            Some(token) => token,
            None => panic!(
                "onrush-test: could not obtain a CSRF token for a form submission to {target}: \
                 GET {target} (then {target}/new, then /) rendered no `data-rush-csrf=\"…\"` \
                 attribute, no `name=\"csrf-token\"` meta tag, and no `name=\"_csrf_token\"` \
                 hidden input, and no token was cached from an earlier response. Render a page \
                 that embeds the token (a `Form` built with `.csrf(session.csrf_token())`, or a \
                 `live_container`), pass an explicit (\"_csrf_token\", …) field, or use `request()` \
                 to bypass auto-injection."
            ),
        }
    }

    /// Send one request through the router, then absorb its cookies and any CSRF
    /// token its body exposes.
    async fn perform(
        &self,
        method: &str,
        path: &str,
        headers: &[(String, String)],
        body: Body,
    ) -> TestResponse {
        let cookie_header = {
            let jar = self.jar.lock().unwrap();
            (!jar.cookies.is_empty()).then(|| jar.cookie_header())
        };
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(value) = cookie_header {
            builder = builder.header(header::COOKIE, value);
        }
        for (name, value) in headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        if !headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("host")) {
            builder = builder.header(header::HOST, self.host.as_str());
        }
        let request = builder
            .body(body)
            .unwrap_or_else(|e| panic!("onrush-test: could not build {method} {path}: {e}"));

        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("the router service is infallible");
        let (parts, body) = response.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX)
            .await
            .unwrap_or_else(|e| {
                panic!("onrush-test: could not read the {method} {path} response body: {e}")
            });
        let text = String::from_utf8_lossy(&bytes).into_owned();

        {
            let mut jar = self.jar.lock().unwrap();
            jar.absorb(&parts.headers, self.session_cookie);
            if let Some(token) = scrape_csrf_token(&text) {
                jar.csrf_token = Some(token);
            } else if jar.csrf_token.is_none()
                && let (Some(secret), Some(cookie)) =
                    (self.secret.as_deref(), jar.cookies.get(self.session_cookie))
            {
                // A redirect or a JSON reply renders no token, yet the session cookie
                // still holds it. Read it from there, so `post_form` works after `request()`.
                jar.csrf_token = Session::verify(cookie, secret).csrf_token_if_set();
            }
        }

        TestResponse {
            method: method.to_ascii_uppercase(),
            path: path.to_string(),
            status: parts.status,
            headers: parts.headers,
            body: text,
        }
    }
}

impl Jar {
    /// Fold a response's `Set-Cookie` headers into the jar. Deletions — an emptied
    /// value, `Max-Age<=0`, or the classic `Expires=…1970…` — remove the cookie.
    /// When the *session* cookie (`session_cookie` — the mode-appropriate name; see
    /// `TestClient::session_cookie`) is replaced or deleted, the cached CSRF token
    /// is dropped too (the new session may carry a different one); the next page
    /// that embeds a token re-fills the cache.
    fn absorb(&mut self, headers: &HeaderMap, session_cookie: &str) {
        for set_cookie in headers.get_all(header::SET_COOKIE) {
            let Ok(raw) = set_cookie.to_str() else {
                continue;
            };
            let mut parts = raw.split(';');
            let Some((name, value)) = parts.next().and_then(|nv| nv.split_once('=')) else {
                continue;
            };
            let (name, value) = (name.trim().to_string(), value.trim().to_string());
            let deleted = value.is_empty()
                || parts.any(|attr| match attr.trim().split_once('=') {
                    Some((k, v)) if k.trim().eq_ignore_ascii_case("max-age") => {
                        v.trim().parse::<i64>().map(|n| n <= 0).unwrap_or(false)
                    }
                    Some((k, v)) if k.trim().eq_ignore_ascii_case("expires") => v.contains("1970"),
                    _ => false,
                });

            if name == session_cookie && (deleted || self.cookies.get(&name) != Some(&value)) {
                self.csrf_token = None;
            }
            if deleted {
                self.cookies.remove(&name);
            } else {
                self.cookies.insert(name, value);
            }
        }
    }

    /// The jar as one `Cookie:` header value.
    fn cookie_header(&self) -> String {
        self.cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

// ---------------------------------------------------------------------------
// HtmxTestClient
// ---------------------------------------------------------------------------

/// A [`TestClient`] view that sends every request as htmx would. Made by
/// [`TestClient::htmx`].
///
/// Borrows the client rather than copying it, so the cookie jar, session and
/// cached CSRF token are shared: `client.htmx()` and `client` are the same browser,
/// one just announcing itself as htmx.
pub struct HtmxTestClient<'a> {
    client: &'a TestClient,
    headers: Vec<(String, String)>,
}

impl<'a> HtmxTestClient<'a> {
    /// Also send `HX-Target` — the element htmx would swap into, in htmx 4's
    /// `tag#id` form (`"div#results"`). For routes that vary on it.
    pub fn target(mut self, element: &str) -> Self {
        self.headers
            .push(("hx-target".to_string(), element.to_string()));
        self
    }

    /// Also send `HX-Source` — the element that triggered the request, in htmx 4's
    /// `tag#id` form (`"button#save"`). This is htmx 4's replacement for htmx 2's
    /// `HX-Trigger` request header; there is deliberately no `trigger()` here,
    /// since htmx 4 doesn't send that.
    pub fn source(mut self, element: &str) -> Self {
        self.headers
            .push(("hx-source".to_string(), element.to_string()));
        self
    }

    /// Mark the request as boosted (`HX-Boosted`), as an `hx-boost` navigation is.
    pub fn boosted(mut self) -> Self {
        self.headers
            .push(("hx-boosted".to_string(), "true".to_string()));
        self
    }

    fn header_refs(&self) -> Vec<(&str, &str)> {
        self.headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect()
    }

    /// `GET` a path as htmx.
    pub async fn get(&self, path: &str) -> TestResponse {
        self.client
            .request("GET", path, &self.header_refs(), Vec::new())
            .await
    }

    /// `POST` a url-encoded form as htmx would submit it — CSRF token injected,
    /// exactly like [`TestClient::post_form`].
    pub async fn post_form(&self, path: &str, fields: &[(&str, &str)]) -> TestResponse {
        self.submit("post", path, fields).await
    }

    /// [`TestClient::post_fields`] as htmx: any collection of pairs, owned or borrowed.
    pub async fn post_fields<I>(&self, path: &str, fields: I) -> TestResponse
    where
        I: IntoIterator,
        I::Item: FormPair,
    {
        let owned = owned_pairs(fields);
        let refs: Vec<(&str, &str)> = owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        self.submit("post", path, &refs).await
    }

    /// Submit a form as htmx, using the `_method` override convention — the shape
    /// `Form::hx().method("delete")` renders. See [`TestClient::submit`].
    pub async fn submit(&self, method: &str, path: &str, fields: &[(&str, &str)]) -> TestResponse {
        self.client
            .submit_with_headers(method, path, fields, &self.headers)
            .await
    }

    /// An arbitrary request as htmx, with `headers` merged on top of the htmx ones.
    /// Nothing is injected — no CSRF token, no content type — like
    /// [`TestClient::request`].
    pub async fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: impl Into<Vec<u8>>,
    ) -> TestResponse {
        let mut merged = self.header_refs();
        merged.extend_from_slice(headers);
        self.client.request(method, path, &merged, body).await
    }
}

// ---------------------------------------------------------------------------
// TestResponse
// ---------------------------------------------------------------------------

/// A buffered response with assertion helpers.
///
/// Assertions are chainable (they return `&Self`) and panic with the request's
/// method, path, the actual status, and an excerpt of the body — enough context to
/// diagnose a failure from the test output alone.
#[derive(Debug)]
pub struct TestResponse {
    method: String,
    path: String,
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl TestResponse {
    /// The response status.
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// The response body as text with the Fluent bidi isolation marks (U+2066 to U+2069) removed.
    ///
    /// Fluent wraps each interpolated `{ $arg }` in these invisible marks. A plain
    /// `text().contains("at least 0")` then fails on a page that shows `at least \u{2068}0\u{2069}`.
    /// Use this method to compare text, or call `assert_text_contains`, which strips them too.
    /// The raw body stays in [`text`](Self::text).
    pub fn plain_text(&self) -> String {
        strip_bidi_isolates(&self.body)
    }

    /// The text a person reads on the page: tags removed, entities decoded (`&#x27;` is `'`, `&rarr;` is an arrow; every numeric entity and the common named ones),
    /// bidi isolation marks removed and runs of white space collapsed to one space.
    ///
    /// The content of `<script>`, `<style>` and comments is dropped. A block tag (`<p>`, `<td>`,
    /// `<li>`, `<br>`, ..) separates words with a space. An inline tag (`<b>`, `<a>`, `<span>`, ..)
    /// does not: `a <b>b</b>c` reads `a bc`. Use it to assert on what a page says without the
    /// markup: `assert!(page.visible_text().contains("Total: 12.50"))`. The raw body stays in
    /// [`text`](Self::text).
    pub fn visible_text(&self) -> String {
        visible_text(&self.body)
    }

    /// The id of the record that this response created, parsed as `K`.
    ///
    /// Two shapes carry it. A JSON body with an `id` (a `201` from the JSON API) gives that `id`,
    /// a string or a number. A redirect (a `303` from a derived page or a controller) gives the
    /// last segment of the `Location` path, ignoring a trailing `/edit`, a query and a fragment:
    /// `/posts/3f2c.../` or `/posts/3f2c...?flash=1` give `3f2c...`. The `HX-Redirect` of an htmx
    /// request counts as a redirect. A nested member page (`/orders/7/lines/9`) gives `9`.
    ///
    /// ```ignore
    /// let id: Uuid = client.post_form("/posts", &[("title", "Hi")]).await.created_id();
    /// let id: i64 = client.post_json("/api/posts", &json!({"title": "Hi"})).await.created_id();
    /// ```
    ///
    /// Panics, with the request and the body, when the response holds no id or `K` cannot parse it.
    #[track_caller]
    pub fn created_id<K>(&self) -> K
    where
        K: std::str::FromStr,
        K::Err: std::fmt::Debug,
    {
        let raw = self.created_id_text().unwrap_or_else(|| {
            panic!(
                "created_id failed: {} carries no id: expected a JSON body with `id` or a redirect \
                 to a member page; body: {}",
                self.describe(),
                self.excerpt()
            )
        });
        raw.parse::<K>().unwrap_or_else(|e| {
            panic!(
                "created_id failed: {} gave the id {raw:?}, which does not parse as {}: {e:?}",
                self.describe(),
                std::any::type_name::<K>()
            )
        })
    }

    /// The id text of [`created_id`](Self::created_id): the JSON `id`, else the path of `Location`.
    fn created_id_text(&self) -> Option<String> {
        if let Ok(serde_json::Value::Object(map)) = serde_json::from_str(&self.body) {
            match map.get("id") {
                Some(serde_json::Value::String(id)) => return Some(id.clone()),
                Some(serde_json::Value::Number(id)) => return Some(id.to_string()),
                _ => {}
            }
        }
        let target = self.redirect_target().or_else(|| self.hx_redirect())?;
        let path = match target.split_once("://") {
            Some((_, rest)) => rest.find('/').map_or("/", |i| &rest[i..]),
            None => target,
        };
        let path = path.split(['?', '#']).next().unwrap_or(path);
        let mut segments = path
            .split('/')
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>();
        if segments.last() == Some(&"edit") {
            segments.pop();
        }
        segments.last().map(|s| (*s).to_string())
    }

    /// The response body as text.
    ///
    /// It returns an owned `String`, so `let page = client.get("/").await.text();` compiles.
    /// (Before 0.31 it borrowed from the response, and that `let` was error E0716.)
    pub fn text(&self) -> String {
        self.body.clone()
    }

    /// A response header's value, by (case-insensitive) name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    /// Where a redirect points: the `Location` header, if this is a 3xx response.
    pub fn redirect_target(&self) -> Option<&str> {
        if self.status.is_redirection() {
            self.header("location")
        } else {
            None
        }
    }

    /// Where an **htmx** redirect points: the `HX-Redirect` header.
    ///
    /// Not a 3xx — that's the whole point. `fetch` follows a 3xx transparently, so
    /// onrush answers an htmx request with a 2xx carrying this header instead (see
    /// `onrush_web::response::redirect_for`). [`redirect_target`](Self::redirect_target)
    /// returns `None` for such a response, which is why this exists separately.
    pub fn hx_redirect(&self) -> Option<&str> {
        self.header("hx-redirect")
    }

    /// Assert this response tells htmx to navigate to `to` (an `HX-Redirect`).
    #[track_caller]
    pub fn assert_hx_redirect(&self, to: &str) -> &Self {
        match self.hx_redirect() {
            Some(target) if target == to => self,
            Some(target) => panic!(
                "assert_hx_redirect({to:?}) failed: {} sends HX-Redirect to {target:?} instead",
                self.describe()
            ),
            None if self.status.is_redirection() => panic!(
                "assert_hx_redirect({to:?}) failed: {} is a plain {} redirect with no \
                 HX-Redirect header. htmx follows a 3xx with `fetch` and swaps the target \
                 page's body — pass the session to `redirect_for`/`redirect_with_flash` so \
                 an htmx request gets HX-Redirect instead.",
                self.describe(),
                self.status.as_u16()
            ),
            None => panic!(
                "assert_hx_redirect({to:?}) failed: {} has no HX-Redirect header; body: {}",
                self.describe(),
                self.excerpt()
            ),
        }
    }

    /// Assert the body is a bare fragment — not a whole document.
    ///
    /// The check a fragment route actually needs: a handler that quietly fell back
    /// to the full page still returns 200 with the right text in it, so
    /// `assert_ok().assert_text_contains(…)` passes either way.
    #[track_caller]
    pub fn assert_fragment(&self) -> &Self {
        if let Some(marker) = self.full_document_marker() {
            panic!(
                "assert_fragment failed: {} returned a full document (found {marker:?}) — \
                 the htmx path rendered the whole page. If this route uses \
                 `page_template`'s partial convention, check the `_`-prefixed template \
                 exists and that the request carried HX-Request (`client.htmx()`); \
                 body: {}",
                self.describe(),
                self.excerpt()
            );
        }
        self
    }

    /// Assert the body *is* a whole document — the inverse of
    /// [`assert_fragment`](Self::assert_fragment), for pinning that a plain
    /// navigation still gets the full page.
    #[track_caller]
    pub fn assert_full_page(&self) -> &Self {
        if self.full_document_marker().is_none() {
            panic!(
                "assert_full_page failed: {} returned a fragment, not a document; body: {}",
                self.describe(),
                self.excerpt()
            );
        }
        self
    }

    /// The marker that makes this body look like a whole document, if any.
    fn full_document_marker(&self) -> Option<&'static str> {
        let head = self.body.trim_start();
        // Case-insensitive on the doctype only: `<html` from a template is
        // lowercase by convention, but a doctype is written both ways in the wild.
        if head.len() >= 9 && head[..9.min(head.len())].eq_ignore_ascii_case("<!doctype") {
            return Some("<!DOCTYPE");
        }
        ["<html", "<HTML"]
            .into_iter()
            .find(|marker| self.body.contains(marker))
    }

    /// Assert an out-of-band flash banner rides along with this response — what
    /// `fragment_with_flash` appends so a message shows on the swap.
    #[track_caller]
    pub fn assert_oob_flash_contains(&self, needle: &str) -> &Self {
        if !self.body.contains("hx-swap-oob") {
            panic!(
                "assert_oob_flash_contains({needle:?}) failed: {} carries no \
                 `hx-swap-oob` element — `fragment` leaves a pending flash pending; \
                 `fragment_with_flash` is the one that renders it out of band. \
                 Body: {}",
                self.describe(),
                self.excerpt()
            );
        }
        if !self.body.contains(needle) {
            panic!(
                "assert_oob_flash_contains({needle:?}) failed: {} has an out-of-band \
                 element but not that text; body: {}",
                self.describe(),
                self.excerpt()
            );
        }
        self
    }

    /// The body parsed as JSON. Panics (with context) if it isn't valid JSON.
    #[track_caller]
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| {
            panic!(
                "json() failed: {} but the body is not valid JSON ({e}); body: {}",
                self.describe(),
                self.excerpt()
            )
        })
    }

    /// Assert a 2xx status.
    #[track_caller]
    pub fn assert_ok(&self) -> &Self {
        if !self.status.is_success() {
            panic!(
                "assert_ok failed: {} (expected a 2xx); body: {}",
                self.describe(),
                self.excerpt()
            );
        }
        self
    }

    /// Assert an exact status code.
    #[track_caller]
    pub fn assert_status(&self, code: u16) -> &Self {
        if self.status.as_u16() != code {
            panic!(
                "assert_status({code}) failed: {}; body: {}",
                self.describe(),
                self.excerpt()
            );
        }
        self
    }

    /// Assert this is a redirect (3xx) pointing exactly at `to`.
    #[track_caller]
    pub fn assert_redirect(&self, to: &str) -> &Self {
        if !self.status.is_redirection() {
            panic!(
                "assert_redirect({to:?}) failed: {} (expected a 3xx); body: {}",
                self.describe(),
                self.excerpt()
            );
        }
        match self.header("location") {
            Some(loc) if loc == to => self,
            Some(loc) => panic!(
                "assert_redirect({to:?}) failed: {} redirects to {loc:?} instead",
                self.describe()
            ),
            None => panic!(
                "assert_redirect({to:?}) failed: {} has no Location header",
                self.describe()
            ),
        }
    }

    /// Assert the body contains `needle` as visible text.
    ///
    /// Matches against either the raw body or its HTML-entity-decoded form, so an
    /// assertion is written in the words a *reader* sees, not in the bytes the
    /// template engine emitted. minijinja auto-escapes far more than the three
    /// characters that strictly need it — an apostrophe becomes `&#x27;`, a slash
    /// `&#x2f;` — so `assert_text_contains("Comment can't be blank.")` would never
    /// match the raw body even though that is exactly what the page displays.
    /// Decoding first makes the assertion say what it means. Tests that
    /// deliberately assert on *escaped* output (e.g. `&lt;b&gt;` to prove escaping)
    /// still match against the raw body, which is checked first.
    ///
    /// If that fails, it retries with the Unicode bidi isolate marks
    /// (U+2066–U+2069) stripped from the body: Fluent wraps interpolated
    /// `{ $args }` in them by default, so `"Hello, Ada!"` is on the page as
    /// `"Hello, \u{2068}Ada\u{2069}!"` and would otherwise never match. (An app
    /// that wants none of them can turn them off at the source with
    /// `I18n::builder(..).use_isolating(false)`.)
    #[track_caller]
    pub fn assert_text_contains(&self, needle: &str) -> &Self {
        if !self.body.contains(needle)
            && !decode_html_entities(&self.body).contains(needle)
            && !strip_bidi_isolates(&decode_html_entities(&self.body)).contains(needle)
        {
            panic!(
                "assert_text_contains({needle:?}) failed: {}; body: {}",
                self.describe(),
                self.excerpt()
            );
        }
        self
    }

    /// `"GET /posts returned 200 OK"` — the shared prefix of every panic message.
    fn describe(&self) -> String {
        format!("{} {} returned {}", self.method, self.path, self.status)
    }

    /// The first few hundred characters of the body, for panic messages.
    fn excerpt(&self) -> String {
        const LIMIT: usize = 400;
        let trimmed = self.body.trim();
        let mut out: String = trimmed.chars().take(LIMIT).collect();
        if trimmed.chars().count() > LIMIT {
            out.push('…');
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Multipart encoding
// ---------------------------------------------------------------------------

/// A boundary that no realistic payload contains: a fixed prefix plus wall-clock
/// nanoseconds and a process-wide counter, so concurrent tests never collide.
fn unique_boundary() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "onrush-test-{nanos:032x}-{:08x}",
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// Encode text fields and files as a `multipart/form-data` body, the way a
/// browser does: text parts first (matching document order in a rendered form,
/// where hidden fields precede the file picker), then file parts with their
/// `filename` and `Content-Type`.
fn encode_multipart(
    boundary: &str,
    fields: &[(String, String)],
    files: &[(&str, &str, &str, &[u8])],
) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n",
                escape_disposition(name)
            )
            .as_bytes(),
        );
        body.extend_from_slice(value.as_bytes());
        body.extend_from_slice(b"\r\n");
    }
    for (name, filename, content_type, bytes) in files {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"; \
                 filename=\"{}\"\r\nContent-Type: {content_type}\r\n\r\n",
                escape_disposition(name),
                escape_disposition(filename)
            )
            .as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

/// Make a name/filename safe inside a quoted `Content-Disposition` parameter:
/// backslash-escape quotes and drop CR/LF (which would end the header line).
fn escape_disposition(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\r', '\n'], "")
}

// ---------------------------------------------------------------------------
// CSRF scraping
// ---------------------------------------------------------------------------

/// One `name`/`value` form pair, owned or borrowed: `(&str, &str)`, `(String, String)`,
/// `(&str, String)`, or a reference to any of them. It is the item type that
/// [`TestClient::post_fields`] takes.
pub trait FormPair {
    /// The pair as two string slices.
    fn as_pair(&self) -> (&str, &str);
}

impl<K: AsRef<str>, V: AsRef<str>> FormPair for (K, V) {
    fn as_pair(&self) -> (&str, &str) {
        (self.0.as_ref(), self.1.as_ref())
    }
}

impl<K: AsRef<str>, V: AsRef<str>> FormPair for &(K, V) {
    fn as_pair(&self) -> (&str, &str) {
        (self.0.as_ref(), self.1.as_ref())
    }
}

fn owned_pairs<I>(fields: I) -> Vec<(String, String)>
where
    I: IntoIterator,
    I::Item: FormPair,
{
    fields
        .into_iter()
        .map(|pair| {
            let (k, v) = pair.as_pair();
            (k.to_string(), v.to_string())
        })
        .collect()
}

/// Find a CSRF token in rendered HTML: the `data-rush-csrf="…"` attribute a
/// live mount emits, a `<meta name="csrf-token" content="…">` tag, or the
/// `name="_csrf_token"` hidden input the form builder emits — all attribute
/// order independent.
fn scrape_csrf_token(html: &str) -> Option<String> {
    if let Some(token) = quoted_value_after(html, "data-rush-csrf=\"") {
        return Some(token);
    }
    tag_scoped_value(html, "name=\"csrf-token\"", "content=\"")
        .or_else(|| tag_scoped_value(html, "name=\"_csrf_token\"", "value=\""))
}

/// Elements that sit inside a line of text: removing one joins the words around it.
const INLINE_TAGS: &[&str] = &[
    "a", "abbr", "b", "bdi", "bdo", "cite", "code", "data", "del", "dfn", "em", "i", "ins", "kbd",
    "label", "mark", "q", "s", "samp", "small", "span", "strong", "sub", "sup", "time", "u", "var",
];

/// The text of an HTML page: see [`TestResponse::visible_text`].
fn visible_text(html: &str) -> String {
    let mut text = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        text.push_str(&rest[..open]);
        rest = &rest[open..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            rest = comment.find("-->").map_or("", |end| &comment[end + 3..]);
            continue;
        }
        // A tag starts with a letter, `/` and a letter, `!` or `?` (HTML). Any other `<`
        // (`a < b`, `<3`) is text.
        let after = &rest[1..];
        let is_tag = match after.as_bytes() {
            [b'/', c, ..] => c.is_ascii_alphabetic(),
            [c, ..] => c.is_ascii_alphabetic() || *c == b'!' || *c == b'?',
            [] => false,
        };
        if !is_tag {
            text.push('<');
            rest = after;
            continue;
        }
        // The end of the tag: the first `>` outside a quoted attribute value.
        let mut quote = None;
        let close = after.char_indices().find_map(|(i, c)| {
            match (quote, c) {
                (None, '"' | '\'') => quote = Some(c),
                (Some(q), c) if c == q => quote = None,
                (None, '>') => return Some(i),
                _ => {}
            }
            None
        });
        let Some(close) = close else {
            // A tag that never ends: the rest is not text.
            rest = "";
            break;
        };
        let tag = &after[..close];
        rest = &after[close + 1..];
        if tag.starts_with('!') || tag.starts_with('?') {
            // `<!doctype html>`, `<?xml ..?>`.
            continue;
        }
        let name = tag
            .trim_start_matches('/')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase();
        if !tag.starts_with('/') && matches!(name.as_str(), "script" | "style") {
            let closing = format!("</{name}");
            let lower = rest.to_ascii_lowercase();
            rest = match lower.find(&closing) {
                Some(at) => rest[at..].find('>').map_or("", |end| &rest[at + end + 1..]),
                None => "",
            };
        }
        if !INLINE_TAGS.contains(&name.as_str()) {
            text.push(' ');
        }
    }
    text.push_str(rest);
    decode_html_entities(&strip_bidi_isolates(&text))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// `s` without the bidi isolate marks U+2066–U+2069 (see `assert_text_contains`).
fn strip_bidi_isolates(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(*c, '\u{2066}'..='\u{2069}'))
        .collect()
}

/// Decode the HTML entities a rendered page carries, so a text assertion matches the
/// *visible* text rather than the escaped bytes.
///
/// minijinja's auto-escaping goes beyond the three characters HTML strictly
/// requires: `'` becomes `&#x27;`, `"` becomes `&quot;`, and `/` becomes `&#x2f;`.
/// So "Comment can&#x27;t be blank." is what a page renders for text a human reads
/// as "Comment can't be blank." — the entity form is an implementation detail of the
/// engine, not something an assertion should have to spell.
///
/// Both named and numeric (`&#39;`, `&#x27;`) forms are handled, since the numeric
/// spellings are what minijinja emits and the named ones are what a hand-written
/// template or fixture is likely to contain. Unknown or malformed entities are left
/// untouched: this decodes what it recognizes and never guesses.
fn decode_html_entities(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        // An entity name is short (the longest one here is `thinsp`, a number is at most 8
        // digits): a far `;` is not the end of an entity.
        if bytes[i] == b'&'
            && let Some(rel_semi) = s[i + 1..].find(';')
            && rel_semi <= 10
        {
            let name = &s[i + 1..i + 1 + rel_semi];
            let decoded = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some('\u{a0}'),
                _ if name.starts_with("#x") || name.starts_with("#X") => {
                    numeric_entity(&name[2..], 16)
                }
                _ if name.starts_with('#') => numeric_entity(&name[1..], 10),
                _ => named_entity(name),
            };
            if let Some(c) = decoded {
                out.push(c);
                i += 1 + rel_semi + 1;
                continue;
            }
        }
        let ch = s[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// A numeric entity in `radix`: digits only (no sign, no space), a scalar value that is not
/// `NUL` and not a surrogate. Anything else is not decoded.
fn numeric_entity(digits: &str, radix: u32) -> Option<char> {
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    u32::from_str_radix(digits, radix)
        .ok()
        .and_then(char::from_u32)
        .filter(|&c| c != '\0')
}

/// The common named entities beyond the five that a template engine escapes: arrows, dashes,
/// quotes, the ellipsis and a few symbols. Any other name is left as text.
fn named_entity(name: &str) -> Option<char> {
    Some(match name {
        "rarr" => '\u{2192}',
        "larr" => '\u{2190}',
        "uarr" => '\u{2191}',
        "darr" => '\u{2193}',
        "hellip" => '\u{2026}',
        "mdash" => '\u{2014}',
        "ndash" => '\u{2013}',
        "lsquo" => '\u{2018}',
        "rsquo" => '\u{2019}',
        "ldquo" => '\u{201c}',
        "rdquo" => '\u{201d}',
        "laquo" => '\u{ab}',
        "raquo" => '\u{bb}',
        "middot" => '\u{b7}',
        "bull" => '\u{2022}',
        "times" => '\u{d7}',
        "copy" => '\u{a9}',
        "reg" => '\u{ae}',
        "trade" => '\u{2122}',
        "deg" => '\u{b0}',
        "euro" => '\u{20ac}',
        "pound" => '\u{a3}',
        "yen" => '\u{a5}',
        "cent" => '\u{a2}',
        "check" => '\u{2713}',
        "ensp" => '\u{2002}',
        "emsp" => '\u{2003}',
        "thinsp" => '\u{2009}',
        _ => return None,
    })
}

/// Within each tag carrying `anchor` (e.g. `name="_csrf_token"`), read the
/// double-quoted value of `value_attr` wherever it sits in the tag — attribute
/// order isn't guaranteed.
fn tag_scoped_value(html: &str, anchor: &str, value_attr: &str) -> Option<String> {
    let mut from = 0;
    while let Some(found) = html[from..].find(anchor) {
        let at = from + found;
        let tag_start = html[..at].rfind('<').unwrap_or(0);
        let tag_end = html[at..].find('>').map_or(html.len(), |i| at + i);
        if let Some(token) = quoted_value_after(&html[tag_start..tag_end], value_attr) {
            return Some(token);
        }
        from = at + anchor.len();
    }
    None
}

/// The double-quoted value following `marker`, if non-empty.
fn quoted_value_after(haystack: &str, marker: &str) -> Option<String> {
    let start = haystack.find(marker)? + marker.len();
    let rest = &haystack[start..];
    let value = &rest[..rest.find('"')?];
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

/// Named browsers in one application. Reusing a name reuses its cookies.
/// Different names start with independent sessions, including on the same account.
pub struct Scenario {
    client: TestClient,
    browsers: std::collections::BTreeMap<String, TestClient>,
}

impl Scenario {
    pub fn new(client: TestClient) -> Self {
        Self {
            client,
            browsers: Default::default(),
        }
    }
    pub fn browser(&mut self, name: &str) -> TestClient {
        self.browsers
            .entry(name.to_string())
            .or_insert_with(|| self.client.new_browser())
            .clone()
    }
    pub fn browsers<const N: usize>(&mut self, names: [&str; N]) -> [TestClient; N] {
        names.map(|name| self.browser(name))
    }
}
impl TestClient {
    /// Open a successful page and return the HTML for further assertions.
    pub async fn page(&self, path: &str) -> String {
        let response = self.get(path).await;
        assert_eq!(
            response.status().as_u16(),
            200,
            "GET {path}: {}",
            response.text()
        );
        response.text()
    }
    /// Submit a CSRF-protected form and return the 303 redirect target.
    pub async fn submit_redirect(&self, path: &str, fields: &[(&str, &str)]) -> String {
        let response = self.post_form(path, fields).await;
        assert_eq!(
            response.status().as_u16(),
            303,
            "POST {path}: {}",
            response.text()
        );
        response
            .header("location")
            .expect("missing Location")
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn visible_text_reads_a_quoted_gt_and_a_lone_lt() {
        // A `>` in an attribute value does not end the tag; a `<` before a non-letter is text.
        assert_eq!(
            visible_text(r#"<p title="a > b" data-x='c>d'>Price &lt; 5</p><p>1 <2 and 3 < 4</p>"#),
            "Price < 5 1 <2 and 3 < 4"
        );
        // An entity that spells a tag stays text.
        assert_eq!(visible_text("<td>&lt;script&gt;x</td>"), "<script>x");
        // An upper-case script is dropped too.
        assert_eq!(visible_text("a<SCRIPT>b()</SCRIPT>c"), "a c");
    }

    use super::*;

    #[test]
    fn decodes_the_entities_a_rendered_page_carries() {
        // Exactly what minijinja's auto-escaping emits for this text, verbatim.
        assert_eq!(
            decode_html_entities("can&#x27;t &amp; &quot;x&quot; &lt;a&gt; &#x2f;p"),
            "can't & \"x\" <a> /p"
        );
        // The named/decimal spellings a hand-written template or fixture may use.
        assert_eq!(decode_html_entities("&#39;&#34;"), "'\"");
        assert_eq!(decode_html_entities("&apos;"), "'");
        // Named entities beyond the five of the escaper, and numeric ones of any size.
        assert_eq!(
            decode_html_entities("a &rarr; b &mdash; c&hellip; &#8594; &#x1F600; &copy;"),
            "a \u{2192} b \u{2014} c\u{2026} \u{2192} \u{1F600} \u{a9}"
        );
        assert_eq!(
            visible_text("<td>Open&nbsp;&rarr;&nbsp;Done &amp; it&#39;s</td>"),
            "Open \u{2192} Done & it's"
        );
        // Unknown / malformed entities are left untouched.
        assert_eq!(decode_html_entities("a & b &nope; c"), "a & b &nope; c");
        // One decode only: `&amp;rarr;` is the text `&rarr;`, not an arrow.
        assert_eq!(decode_html_entities("&amp;rarr; &amp;#39;"), "&rarr; &#39;");
        // A sign, a space, no digits, a value out of range, a surrogate or `NUL`: left as text.
        for raw in [
            "&#+65;",
            "&#-65;",
            "&# 65;",
            "&#x+41;",
            "&#;",
            "&#x;",
            "&#99999999;",
            "&#x110000;",
            "&#xD800;",
            "&#0;",
            "&RARR;",
            "&rarr",
            "&;",
        ] {
            assert_eq!(decode_html_entities(raw), raw, "{raw}");
        }
        // A `;` far after the `&` ends no entity; multi-byte text around an `&` stays whole.
        assert_eq!(
            decode_html_entities("Zażółć & gęślą; jaźń &rarr;"),
            "Zażółć & gęślą; jaźń \u{2192}"
        );
        assert_eq!(decode_html_entities("é&é;&#233;"), "é&é;é");
        assert_eq!(decode_html_entities("&"), "&");
        assert_eq!(decode_html_entities("plain text"), "plain text");
    }

    #[test]
    fn scrapes_the_live_mount_attribute() {
        let html = r#"<div data-rush-live="x" data-rush-csrf="tok123"></div>"#;
        assert_eq!(scrape_csrf_token(html), Some("tok123".to_string()));
    }

    #[test]
    fn scrapes_the_hidden_input_in_either_attribute_order() {
        let name_first = r#"<input type="hidden" name="_csrf_token" value="abc">"#;
        assert_eq!(scrape_csrf_token(name_first), Some("abc".to_string()));
        // The old hand-rolled `between(name=…, value=…)` scrapers broke on this.
        let value_first = r#"<input value="abc" type="hidden" name="_csrf_token">"#;
        assert_eq!(scrape_csrf_token(value_first), Some("abc".to_string()));
    }

    #[test]
    fn scrapes_the_layout_meta_tag_in_either_attribute_order() {
        let content_last = r#"<meta name="csrf-token" content="m1">"#;
        assert_eq!(scrape_csrf_token(content_last), Some("m1".to_string()));
        let content_first = r#"<meta content="m2" name="csrf-token">"#;
        assert_eq!(scrape_csrf_token(content_first), Some("m2".to_string()));
    }

    #[test]
    fn skips_a_tokenless_input_and_finds_a_later_one() {
        let html = r#"<input name="_csrf_token"> <input name="_csrf_token" value="late">"#;
        assert_eq!(scrape_csrf_token(html), Some("late".to_string()));
    }

    #[test]
    fn empty_or_missing_tokens_are_none() {
        assert_eq!(scrape_csrf_token(r#"<p>no token</p>"#), None);
        assert_eq!(scrape_csrf_token(r#"<div data-rush-csrf=""></div>"#), None);
        assert_eq!(
            scrape_csrf_token(r#"<input name="_csrf_token" value="">"#),
            None
        );
    }

    #[test]
    fn cookie_jar_parses_stores_and_deletes() {
        use onrush_web::session::COOKIE_NAME as SESSION_COOKIE;

        let mut jar = Jar {
            cookies: BTreeMap::new(),
            csrf_token: Some("cached".into()),
        };

        let mut headers = HeaderMap::new();
        headers.append(
            header::SET_COOKIE,
            format!("{SESSION_COOKIE}=abc.def; Path=/; HttpOnly; SameSite=Lax; Max-Age=1209600")
                .parse()
                .unwrap(),
        );
        headers.append(header::SET_COOKIE, "theme=dark; Path=/".parse().unwrap());
        jar.absorb(&headers, SESSION_COOKIE);
        assert_eq!(
            jar.cookies.get(SESSION_COOKIE).map(String::as_str),
            Some("abc.def")
        );
        assert_eq!(jar.cookies.get("theme").map(String::as_str), Some("dark"));
        assert_eq!(
            jar.cookie_header(),
            format!("{SESSION_COOKIE}=abc.def; theme=dark")
        );
        // A *new* session cookie invalidated the cached token…
        assert_eq!(jar.csrf_token, None);

        // …re-setting the *same* value keeps a (re-scraped) token.
        jar.csrf_token = Some("tok".into());
        let mut same = HeaderMap::new();
        same.append(
            header::SET_COOKIE,
            format!("{SESSION_COOKIE}=abc.def; Path=/").parse().unwrap(),
        );
        jar.absorb(&same, SESSION_COOKIE);
        assert_eq!(jar.csrf_token.as_deref(), Some("tok"));

        // Deletion via Max-Age=0 removes the cookie and the token.
        let mut deletion = HeaderMap::new();
        deletion.append(
            header::SET_COOKIE,
            format!("{SESSION_COOKIE}=abc.def; Path=/; Max-Age=0")
                .parse()
                .unwrap(),
        );
        jar.absorb(&deletion, SESSION_COOKIE);
        assert_eq!(jar.cookies.get(SESSION_COOKIE), None);
        assert_eq!(jar.csrf_token, None);
        // Deletion via the 1970 Expires idiom works on any cookie.
        let mut expired = HeaderMap::new();
        expired.append(
            header::SET_COOKIE,
            "theme=; Expires=Thu, 01 Jan 1970 00:00:00 GMT"
                .parse()
                .unwrap(),
        );
        jar.absorb(&expired, SESSION_COOKIE);
        assert_eq!(jar.cookies.get("theme"), None);
        assert!(jar.cookies.is_empty());
    }
}
