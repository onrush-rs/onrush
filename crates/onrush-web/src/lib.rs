//! # onrush-web
//!
//! The HTTP layer of [rush](https://github.com/onrush-rs/onrush), built on
//! [`axum`]. It supplies the parts a Phoenix-shaped framework needs on top of raw
//! routing:
//!
//! - [`Onrush`] — boot the app (DB + pub/sub + state) and serve it.
//! - [`Controller`] + [`RouterExt::resources`] — RESTful routes from one trait impl
//!   (with `_method` override dispatched at the route level for HTML forms).
//! - [`crud`] — derived pages: `routes!`'s `resources "/posts" => derived Post { actions publish,
//!   collection draft; resources "/comments" => derived Comment; }` mounts the seven routes
//!   with built-in pages, typed member and collection actions, and a nested child (a resource
//!   whose foreign key is `#[rush(parent)]`), with no controller. Authorization, the parent
//!   check included, lives in the data layer (`ActorRepo::under`, [`Conn::under`](extract::Conn)).
//! - [`middleware::browser_pipeline`] — signed sessions and CSRF, applied as one layer.
//! - [`Session`] + flash — tamper-evident cookie sessions you mutate from handlers.
//! - [`cookie::CookieStore`] — a typed, JSON-backed cookie (optionally signed, same
//!   HMAC machinery as `Session`) for anything that isn't the session itself: a
//!   cart, preferences, a visit counter.
//! - [`response`] helpers — [`page_template`] and its
//!   fragment/redirect siblings.
//! - one [`Result`] — handlers and `main` share `Result<T, onrush_core::Error>`;
//!   `?`-bubbled errors render as the right status code, as an HTML page or a JSON
//!   envelope negotiated per request (see [`error`]).
//!
//! Handlers return [`Result<Response>`](crate::error::Result) and `main` returns
//! [`Result<()>`](crate::error::Result) — the same alias, so errors flow with `?`
//! everywhere and there is no second `Result` to trip over.

#[doc(hidden)]
pub mod admin_seat;
pub mod app;
mod body_limit;
pub mod policy_router;
pub mod timeout;
pub use policy_router::PolicyRouter;
pub mod attachments;
pub mod authz;
pub use onrush_core::{AnyId, IdKind, IdKindMismatch, ParseAnyIdError, RecordId};
pub mod cache;
pub mod change_coalesce;
pub mod change_sink;
pub mod choices;
mod nested_editor;
pub use nested_editor::NestedEditor;
pub mod alerts;
mod notify;
pub use notify::Notifier;
#[cfg(feature = "alert-webhook")]
mod webhook;
#[cfg(feature = "alert-webhook")]
pub use webhook::Webhook;
pub mod controller;
pub mod cookie;
pub mod copy;
pub mod cors;
pub mod crud;
pub mod csp;
pub mod csv;
pub mod data;
pub mod dev_hosts;
mod dev_reload;
pub mod error;
pub mod error_pages;
pub mod extract;
mod form_for;
pub mod htmx;
pub mod idempotency;
pub mod memoize;
pub mod metrics;
pub mod middleware;
pub mod observe;
pub mod operations;
pub mod origin;
pub mod ratelimit;
mod references;
pub mod response;
pub mod router;
pub mod routes;
mod serve;
pub mod session;
pub mod shutdown;
mod spool;
pub mod state;
pub mod staticgen;
pub mod storage;
pub mod upload;

pub use app::Onrush;
pub use authz::{
    Action, Actor, AllowAll, AuthzContext, BearerVerifier, ConnectionRecheckInterval, Policy,
    ResourceRef, SessionAuthVerifier, SharedBearerVerifier, SharedPolicy,
    SharedSessionAuthVerifier, actor_from_request, actor_from_session_checked,
    actor_from_session_unchecked, bearer_token, credential_revoked_topic,
    notify_credential_revoked, session_revoked,
};
pub use axum::http::StatusCode;
pub use cache::{Cache, DEFAULT_MAX_ENTRIES, add_cached_include};
pub use choices::Choices;
pub use controller::Controller;
pub use cookie::{
    Committed, CookieStore, RemovedCookie, SameSite, UnparsedCookieStore, cookie_store, raw_cookie,
    signed_cookie_store,
};
pub use cors::{Cors, cors_layer};
pub use crud::{DefaultPages, ResourcePages};
pub use csp::{CspNonce, CspNonceApplied, CspPolicy};
pub use error::{ApiError, Result};
pub use error_pages::{ErrorPage, ErrorPages, ErrorRequest, RequestHead, resolve_locale};
mod typed_form;
pub use extract::{Conn, MemoCache, Params, Session};
pub use htmx::{
    HxBoosted, HxCurrentUrl, HxElement, HxHistoryRestoreRequest, HxLocation, HxRedirect, HxRefresh,
    HxRequest, HxRequestKind, HxRequestType, HxReselect, HxResponse, HxResponseExt, HxReswap,
    HxRetarget, HxSource, HxTarget, HxTrigger, htmx_only,
};
pub use onrush_core::Result as FormResult;
pub use onrush_core::service::{BoxFuture, FnService, RunningService, Service, service_fn};
/// The `#[memoize]` attribute: per-request memoization, keyed by arguments, with
/// concurrent same-argument callers sharing one in-flight computation. See the
/// [`memoize`](mod@memoize) module for the runtime it expands to and the crate docs' `#[memoize]`
/// chapter for the full guide.
pub use onrush_macros::memoize;
pub use onrush_macros::{FormValue, FromParams};
pub use origin::{OriginConfig, origin_verification, verify_origin};
pub use ratelimit::{KeyedRateLimit, RateLimit, rate_limit};
pub use response::{
    Html, IfNoneMatch, conditional, etag_of, fragment, fragment_with_flash, layout_template,
    page_template, page_template_status, redirect, redirect_for, redirect_with_flash,
    render_template,
};
pub use router::{AppRouter, RouterExt};
pub use session::{Flash, FlashKind};
pub use shutdown::Shutdown;
pub use state::AppState;
pub use staticgen::{StaticCache, StaticPage, static_cache};
pub use storage::{
    LocalStorage, MemoryStorage, SharedStorage, Storage, StoreStream, sanitize_storage_key,
};
#[doc(hidden)]
pub use typed_form::FormFields;
pub use typed_form::{FormValue, FromParams};
pub use upload::{FormData, UploadLimits, UploadedFile};

/// Re-exported so apps can write a custom [`Storage`] (or other async trait) backend
/// without taking a direct `async-trait` dependency: `use onrush_web::async_trait;`.
pub use async_trait::async_trait;
/// Re-export of the underlying [`axum`] so apps don't need a separate dependency.
pub use axum;
/// Verified path building ([`onrush_view::path::build`], the declared-route
/// registry, [`onrush_view::path::Path`]) — the runtime half of `path!`/`routes!`.
/// Re-exported here (rather than only reachable via `onrush_view::path`) so an app
/// that depends on `onrush-web` directly, not just through the `onrush` umbrella,
/// still has one name for it: `onrush_web::path`.
pub use onrush_view::path;

/// `routes!`'s generated `path!` catch-all's diagnostic helper — **not a public
/// API**, called only by code `routes!` itself generates
/// (`$web::__onrush_no_route!(...)`). Re-exported (rather than left reachable
/// only via a direct `onrush-macros` dependency) so the fully-qualified path
/// `routes!` resolves once (`onrush_web`, or `onrush::web` through the
/// umbrella) also reaches this — see `onrush_macros::routes`'s module doc
/// ("Hygiene: one resolved path, fully qualified").
#[doc(hidden)]
pub use onrush_macros::__onrush_no_route;
/// The `routes!` item macro — the compile-time-verified half of "verified
/// paths" (`path!`, `ROUTE_PATTERNS`, the generated `routes()`). Lives in the macro
/// namespace, so this coexists fine with [`routes`](mod@routes) (the module, just below) —
/// `routes! { ... }` and `routes::register(...)` are never ambiguous.
pub use onrush_macros::routes;

/// Everything you want in scope to write a rush web app.
pub mod prelude {
    pub use crate::StatusCode;
    pub use crate::app::Onrush;
    pub use crate::authz::{
        Action, Actor, AllowAll, AuthzContext, ConnectionRecheckInterval, Policy, ResourceRef,
        SessionAuthVerifier, SharedPolicy, SharedSessionAuthVerifier, actor_from_session_checked,
        actor_from_session_unchecked, notify_credential_revoked,
    };
    pub use crate::cache::{Cache, add_cached_include};
    pub use crate::controller::Controller;
    pub use crate::cookie::{
        Committed, CookieStore, RemovedCookie, SameSite, UnparsedCookieStore, cookie_store,
        raw_cookie, signed_cookie_store,
    };
    pub use crate::cors::{Cors, cors_layer};
    pub use crate::crud::{DefaultPages, ResourcePages};
    pub use crate::csp::{CspNonce, CspNonceApplied, CspPolicy};
    pub use crate::dev_hosts::DevHosts;
    pub use crate::error::{ApiError, Result};
    pub use crate::extract::{Conn, MemoCache, Params, Session, parse_query};
    pub use crate::htmx::{
        HxBoosted, HxCurrentUrl, HxElement, HxHistoryRestoreRequest, HxLocation, HxRedirect,
        HxRefresh, HxRequest, HxRequestKind, HxRequestType, HxReselect, HxResponse, HxResponseExt,
        HxReswap, HxRetarget, HxSource, HxTarget, HxTrigger, htmx_only,
    };
    pub use crate::middleware::{
        api_pipeline, browser_pipeline, mark_pipeline_covered, security_headers,
    };
    pub use crate::origin::{OriginConfig, origin_verification, verify_origin};
    pub use crate::policy_router::PolicyRouter;
    pub use crate::{FormValue, FromParams, NestedEditor};
    pub use onrush_core::{AnyId, IdKind, RecordId, uuid::Uuid};
    // Verified path building: `path::build(...)`/`path::table()`/`path::Path`.
    // Deliberately re-exported as the module only, not `path::Path` unqualified —
    // this prelude already re-exports `axum::extract::Path` below (the extractor
    // every `Path(id): Path<Uuid>` handler signature in this codebase spells
    // unqualified), and the two `Path`s can't share the name in one glob import.
    // Reach for the built-path type as `path::Path`.
    pub use crate::path;
    pub use crate::ratelimit::{KeyedRateLimit, RateLimit, rate_limit};
    pub use crate::response::{
        Html, IfNoneMatch, conditional, etag_of, fragment, fragment_with_flash, layout_template,
        page_template, page_template_status, redirect, redirect_for, redirect_with_flash,
        render_template,
    };
    pub use crate::router::{AppRouter, RouterExt};
    // `routes!` the item macro (declare the route table) — and, since a `use`'s
    // path pulls in every namespace it names, `routes::register`/`::all` (the
    // CLI-facing registry module) alongside it for free. Same coexistence as
    // `path`/`Path` above, just macro-vs-module instead of type-vs-type: a macro
    // and a module can share one name because they live in different namespaces.
    pub use crate::routes;
    pub use crate::session::{Flash, FlashKind};
    pub use crate::state::AppState;
    pub use crate::staticgen::{StaticCache, StaticPage, static_cache};
    pub use crate::storage::{LocalStorage, MemoryStorage, SharedStorage, Storage, StoreStream};
    pub use crate::upload::{FormData, UploadLimits, UploadedFile};
    pub use onrush_macros::memoize;

    pub use axum::Extension;
    pub use axum::extract::{Path, Query, State};
    pub use axum::middleware::{from_fn, from_fn_with_state};
    pub use axum::response::{IntoResponse, Response};
    pub use axum::routing::{delete, get, patch, post, put};
    pub use axum::{Json, Router};
}

#[cfg(test)]
mod tests {
    use super::prelude::*;
    use crate::state::AppState;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode, header};
    use onrush_core::Config;
    use onrush_orm::{Repo, Resource};
    use onrush_pubsub::PubSub;
    use tower::ServiceExt;

    #[derive(toasty::Model, Resource)]
    struct Note {
        #[key]
        #[auto]
        id: onrush_orm::uuid::Uuid,
        #[rush(required)]
        body: String,
    }

    struct NotesController;
    impl Controller for NotesController {
        fn base_path() -> &'static str {
            "/notes"
        }

        async fn new(conn: Conn) -> Result<Response> {
            let form = onrush_view::form::Form::new("/notes")
                .csrf(conn.session().csrf_token())
                .field(onrush_view::form::Field::text("body").label("Body"))
                .submit("Create");
            // `Form` returns a `SafeHtml` (finished, already-escaped HTML), so the
            // template prints it with a plain `{{ form }}` instead of `| safe`.
            Ok(conn.render(
                "notes/new.html",
                onrush_view::minijinja::context! {
                    title => "New note",
                    form => form,
                },
            ))
        }

        async fn create(conn: Conn) -> Result<Response> {
            let note: Note = conn.repo().create::<Note>(conn.params()).await?;
            Ok(conn.redirect_flash(&format!("/notes/{}", note.id), Flash::Info, "Note created!"))
        }

        async fn show(conn: Conn) -> Result<Response> {
            let note: Note = conn
                .repo()
                .fetch_or_404::<Note>(conn.id_for::<Note>()?)
                .await?;
            Ok(conn.render(
                "notes/show.html",
                onrush_view::minijinja::context! { title => "Note", body => note.body },
            ))
        }
    }

    async fn test_state() -> AppState {
        // Every handler below renders through `page_template`, so the crate's one
        // test template dir has to exist before the first request.
        crate::response::tests::test_templates();
        let repo = Repo::builder()
            .register::<Note>()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        repo.sync_schema().await.unwrap();
        AppState::new(&Config::for_test(), repo, PubSub::new())
    }

    fn router(state: AppState) -> axum::Router {
        axum::Router::new()
            .resources::<NotesController>()
            .layer(from_fn_with_state(state.clone(), browser_pipeline))
            .with_state(state)
    }

    async fn body_of(resp: axum::response::Response) -> String {
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn extract_between<'a>(haystack: &'a str, start: &str, end: &str) -> Option<&'a str> {
        let i = haystack.find(start)? + start.len();
        let rest = &haystack[i..];
        let j = rest.find(end)?;
        Some(&rest[..j])
    }

    #[tokio::test]
    async fn get_new_form_sets_session_cookie_and_csrf() {
        let state = test_state().await;
        let resp = router(state)
            .oneshot(
                Request::builder()
                    .uri("/notes/new")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().get(header::SET_COOKIE).is_some());
        let html = body_of(resp).await;
        assert!(html.contains("name=\"_csrf_token\""));
    }

    #[tokio::test]
    async fn no_csp_nonce_is_rendered_without_a_managed_csp_policy() {
        // Regression test for a Fable-review finding: `Onrush::serve`'s nonce
        // middleware always mints a nonce, but the *pipeline* must only hand it
        // to the session (and so only render it into the page) when the app
        // actually `manage`d a `CspPolicy` — otherwise every app's HTML grows a
        // `nonce="…"` attribute it never asked for and gets no matching header.
        let state = test_state().await;
        let app = router(state.clone()).layer(axum::middleware::from_fn_with_state(
            state,
            crate::csp::csp_nonce_middleware,
        ));
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/notes/new")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            resp.headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .is_none()
        );
        let html = body_of(resp).await;
        assert!(!html.contains("nonce="));
    }

    #[tokio::test]
    async fn a_csp_nonce_is_rendered_and_the_header_sent_with_a_managed_csp_policy() {
        let state = test_state()
            .await
            .manage(crate::csp::CspPolicy::new(|nonce| {
                format!("script-src 'self' 'nonce-{nonce}'")
            }));
        let app = router(state.clone()).layer(axum::middleware::from_fn_with_state(
            state,
            crate::csp::csp_nonce_middleware,
        ));
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/notes/new")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let header_value = resp
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let html = body_of(resp).await;
        let nonce = header_value
            .strip_prefix("script-src 'self' 'nonce-")
            .and_then(|s| s.strip_suffix('\''))
            .expect("header carries the nonce directive this test's policy built");
        assert!(html.contains(&format!(r#"nonce="{nonce}""#)));
    }

    #[tokio::test]
    async fn post_without_csrf_is_forbidden() {
        let state = test_state().await;
        let resp = router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/notes")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("body=hello"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn full_create_flow_with_csrf_round_trip() {
        let state = test_state().await;
        let app = router(state);

        // 1. GET the form to obtain a session cookie + CSRF token.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/notes/new")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let set_cookie = resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let cookie = set_cookie.split(';').next().unwrap().to_string();
        let html = body_of(resp).await;
        let token = extract_between(&html, "name=\"_csrf_token\" value=\"", "\"")
            .expect("csrf token in form")
            .to_string();

        // 2. POST with the cookie + token → should create and redirect.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/notes")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::COOKIE, cookie.clone())
                    .body(Body::from(format!("body=hello+world&_csrf_token={token}")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let location = resp
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(location.starts_with("/notes/"));

        // 3. GET the created note back.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&location)
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(body_of(resp).await.contains("hello world"));
    }

    #[tokio::test]
    async fn method_override_turns_post_into_delete() {
        // A controller that only implements destroy, to prove _method routing.
        struct OnlyDestroy;
        impl Controller for OnlyDestroy {
            fn base_path() -> &'static str {
                "/things"
            }
            async fn destroy(conn: Conn) -> Result<Response> {
                Ok((StatusCode::OK, format!("destroyed {}", conn.id()?)).into_response())
            }
        }

        let state = test_state().await;
        let app = axum::Router::new()
            .resources::<OnlyDestroy>()
            .layer(from_fn_with_state(state.clone(), browser_pipeline))
            .with_state(state);

        // Need a session + csrf token first.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/things/1")
                    .method("GET")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // show isn't implemented → 501, but a session cookie is still set.
        let set_cookie = resp.headers().get(header::SET_COOKIE);
        // If no cookie (no dirty session), seed one via a dedicated csrf fetch path:
        let _ = set_cookie;

        // Build a session cookie by signing one with a known csrf token.
        let session = Session::empty();
        let token = session.csrf_token();
        let signed = session.sign(Config::for_test().secret_key_base.as_str());
        let cookie = format!("{}={}", crate::session::COOKIE_NAME, signed);

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/things/1")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::COOKIE, cookie)
                    .body(Body::from(format!("_method=DELETE&_csrf_token={token}")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_of(resp).await, "destroyed 1");
    }

    #[tokio::test]
    async fn static_page_is_cached_after_first_hit() {
        use crate::staticgen::{StaticCache, StaticPage, static_cache};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU32, Ordering};

        // Counts how many times the handler actually runs.
        let renders = Arc::new(AtomicU32::new(0));
        let r = renders.clone();
        let cache = StaticCache::in_memory();

        let app = axum::Router::new()
            .route(
                "/about",
                get(move || {
                    let r = r.clone();
                    async move {
                        let n = r.fetch_add(1, Ordering::SeqCst) + 1;
                        StaticPage::new((StatusCode::OK, format!("about #{n}")).into_response())
                            .ttl_secs(60)
                            .into_response()
                    }
                }),
            )
            .layer(from_fn_with_state(cache.clone(), static_cache));

        // First hit renders + stores (MISS).
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/about")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.headers().get("x-rush-cache").unwrap(), "MISS");
        assert_eq!(body_of(resp).await, "about #1");

        // Second hit is served from cache (HIT) — handler did NOT run again.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/about")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.headers().get("x-rush-cache").unwrap(), "HIT");
        assert_eq!(body_of(resp).await, "about #1"); // same content as first render
        assert_eq!(renders.load(Ordering::SeqCst), 1);

        // Purge → next hit re-renders.
        cache.purge("/about");
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/about")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.headers().get("x-rush-cache").unwrap(), "MISS");
        assert_eq!(body_of(resp).await, "about #2");
    }

    #[tokio::test]
    async fn responses_setting_cookies_are_not_cached() {
        use crate::staticgen::{StaticCache, StaticPage, static_cache};

        let cache = StaticCache::in_memory();
        let app = axum::Router::new()
            .route(
                "/personal",
                get(|| async {
                    // A StaticPage that nonetheless sets a cookie must NOT be cached.
                    let mut resp =
                        StaticPage::new((StatusCode::OK, "secret").into_response()).into_response();
                    resp.headers_mut().insert(
                        header::SET_COOKIE,
                        header::HeaderValue::from_static("sid=abc"),
                    );
                    resp
                }),
            )
            .layer(from_fn_with_state(cache.clone(), static_cache));

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/personal")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // Not tagged, and nothing stored.
        assert!(resp.headers().get("x-rush-cache").is_none());
        assert_eq!(cache.len(), 0);
    }

    #[tokio::test]
    async fn requests_with_cookies_do_not_populate_cache() {
        use crate::staticgen::{StaticCache, StaticPage, static_cache};

        let cache = StaticCache::in_memory();
        let app = axum::Router::new()
            .route(
                "/about",
                get(|| async {
                    StaticPage::new((StatusCode::OK, "about").into_response()).into_response()
                }),
            )
            .layer(from_fn_with_state(cache.clone(), static_cache));

        // A request carrying a Cookie is served but must NOT populate the cache
        // (the handler could have rendered per-user content without setting one).
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/about")
                    .header(header::COOKIE, "sid=abc")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(cache.len(), 0);

        // An anonymous request populates it.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/about")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.headers().get("x-rush-cache").unwrap(), "MISS");
        assert_eq!(cache.len(), 1);
    }

    #[tokio::test]
    async fn catch_panic_layer_turns_a_handler_panic_into_500() {
        async fn boom() -> Response {
            panic!("kaboom")
        }
        let app = Onrush::harden(axum::Router::new().route("/boom", get(boom)), 1024);
        let resp = app
            .oneshot(Request::builder().uri("/boom").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        // The panic message is not leaked to the client.
        assert!(!body_of(resp).await.contains("kaboom"));
    }

    #[tokio::test]
    async fn default_body_limit_rejects_oversized_bodies() {
        // Cap at 16 bytes; the handler echoes the body if it ever runs.
        let app = Onrush::harden(
            axum::Router::new().route("/echo", post(|b: String| async move { b })),
            16,
        );
        // 8 bytes → OK.
        let ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/echo")
                    .body(Body::from("12345678"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        // 32 bytes → 413 Payload Too Large (handler never runs).
        let too_big = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/echo")
                    .body(Body::from("x".repeat(32)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(too_big.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn params_extractor_propagates_413_on_oversized_body() {
        // The `Params` extractor must surface the body-limit rejection as 413, not
        // flatten it to 400 (it maps other read errors to 400).
        async fn echo(params: Params) -> String {
            format!("{}", params.0.len())
        }
        let app = Onrush::harden(axum::Router::new().route("/p", post(echo)), 16);
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/p")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("a=".to_string() + &"x".repeat(64)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn bare_member_post_without_method_override_is_405() {
        // A controller with update + destroy, mounted via `resources`.
        struct Things;
        impl Controller for Things {
            fn base_path() -> &'static str {
                "/things"
            }
            async fn update(conn: Conn) -> Result<Response> {
                Ok((StatusCode::OK, format!("updated {}", conn.id()?)).into_response())
            }
        }

        let state = test_state().await;
        let app = axum::Router::new()
            .resources::<Things>()
            .layer(from_fn_with_state(state.clone(), browser_pipeline))
            .with_state(state);

        // Sign a session with a valid CSRF token so we get past CSRF to the dispatcher.
        let session = Session::empty();
        let token = session.csrf_token();
        let signed = session.sign(Config::for_test().secret_key_base.as_str());
        let cookie = format!("{}={}", crate::session::COOKIE_NAME, signed);

        // A bare POST to the member path (no `_method`) must NOT update — it's a 405.
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/things/1")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::COOKIE, cookie)
                    .body(Body::from(format!("_csrf_token={token}")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
        // RFC 9110: the 405 advertises the accepted methods.
        assert_eq!(
            resp.headers().get(header::ALLOW).unwrap(),
            "GET, POST, PUT, PATCH, DELETE"
        );
    }

    #[tokio::test]
    async fn security_headers_are_applied() {
        async fn ok() -> &'static str {
            "ok"
        }
        let app = axum::Router::new()
            .route("/", get(ok))
            .layer(axum::middleware::from_fn(
                crate::middleware::security_headers,
            ));
        let resp = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            resp.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
        assert_eq!(resp.headers().get("x-frame-options").unwrap(), "DENY");
        assert_eq!(
            resp.headers().get("referrer-policy").unwrap(),
            "strict-origin-when-cross-origin"
        );
    }

    #[tokio::test]
    async fn security_headers_preserve_per_route_overrides() {
        // A handler that sets its own X-Frame-Options must keep it (we only fill in
        // defaults via or_insert, never overwrite).
        async fn framed() -> Response {
            (
                [(header::X_FRAME_OPTIONS, "SAMEORIGIN")],
                "in a frame, sometimes",
            )
                .into_response()
        }
        let app =
            axum::Router::new()
                .route("/framed", get(framed))
                .layer(axum::middleware::from_fn(
                    crate::middleware::security_headers,
                ));
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/framed")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // The handler's value wins…
        assert_eq!(
            resp.headers().get(header::X_FRAME_OPTIONS).unwrap(),
            "SAMEORIGIN"
        );
        // …and the other defaults are still applied.
        assert_eq!(
            resp.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
            "nosniff"
        );
    }

    #[tokio::test]
    async fn api_pipeline_csrf_is_conditional_on_a_session_cookie() {
        async fn create() -> Response {
            (StatusCode::OK, "ok").into_response()
        }
        let state = test_state().await;
        let app = axum::Router::new()
            .route("/api/things", post(create))
            .layer(from_fn_with_state(state.clone(), api_pipeline))
            .with_state(state);

        // 1. No session cookie (token-style client) → CSRF doesn't apply → 200.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/things")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // A session cookie carrying a known CSRF token.
        let session = Session::empty();
        let token = session.csrf_token();
        let signed = session.sign(Config::for_test().secret_key_base.as_str());
        let cookie = format!("{}={}", crate::session::COOKIE_NAME, signed);

        // 2. Cookie-authenticated request with no CSRF token → 403.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/things")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, cookie.clone())
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // 3. Cookie + valid X-CSRF-Token → 200.
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/things")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, cookie)
                    .header("x-csrf-token", token)
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    // ----- one Result: `?`-bubbled core Errors render per request format ---------

    /// A router whose handlers return plain `onrush_core::Error`s through the one
    /// `Result`, mounted under each pipeline.
    fn error_router(state: AppState) -> axum::Router {
        async fn missing() -> Result<Response> {
            Err(onrush_core::Error::not_found("the widget"))
        }
        async fn invalid() -> Result<Response> {
            let mut errors = onrush_core::error::ValidationErrors::new();
            errors.add("title", "can't be blank");
            Err(onrush_core::Error::Validation(errors))
        }
        axum::Router::new()
            .route("/html/missing", get(missing))
            .route("/html/invalid", get(invalid))
            .layer(from_fn_with_state(state.clone(), browser_pipeline))
            .merge(
                axum::Router::new()
                    .route("/api/missing", get(missing))
                    .layer(from_fn_with_state(state.clone(), api_pipeline)),
            )
            .with_state(state)
    }

    #[tokio::test]
    async fn bubbled_error_renders_styled_html_under_the_browser_pipeline() {
        let state = test_state().await;
        let resp = error_router(state)
            .oneshot(
                Request::builder()
                    .uri("/html/missing")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = body_of(resp).await;
        // The full styled page (framework CSS), not the minimal core rendering.
        assert!(body.contains("the widget"));
        assert!(body.contains("--accent"));
    }

    #[tokio::test]
    async fn bubbled_error_renders_json_when_the_client_accepts_json() {
        // Same route, same pipeline — the *request* picks the format.
        let state = test_state().await;
        let resp = error_router(state)
            .oneshot(
                Request::builder()
                    .uri("/html/missing")
                    .header(header::ACCEPT, "application/json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = body_of(resp).await;
        assert!(body.contains("\"error\""));
        assert!(body.contains("the widget"));
        assert!(!body.contains("<html"));
    }

    #[tokio::test]
    async fn bubbled_error_defaults_to_json_under_the_api_pipeline() {
        let state = test_state().await;
        let resp = error_router(state)
            .oneshot(
                Request::builder()
                    .uri("/api/missing")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = body_of(resp).await;
        assert!(body.contains("\"error\""));
        assert!(!body.contains("<html"));
    }

    #[tokio::test]
    async fn bubbled_validation_error_is_a_422_page_with_a_way_back() {
        // L6: a handler that just `?`s a validation failure must not strand the user.
        let state = test_state().await;
        let resp = error_router(state)
            .oneshot(
                Request::builder()
                    .uri("/html/invalid")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = body_of(resp).await;
        assert!(body.contains("title"));
        assert!(body.contains("be blank"));
        assert!(body.contains("history.back()"));
    }

    #[tokio::test]
    async fn csrf_rejection_is_json_for_json_clients() {
        // The CSRF 403 produced inside the pipeline goes through the same content
        // negotiation as `?`-bubbled errors.
        let state = test_state().await;
        let resp = router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/notes")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::ACCEPT, "application/json")
                    .body(Body::from("body=hello"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let body = body_of(resp).await;
        assert!(body.contains("\"error\""));
        assert!(!body.contains("<html"));
    }

    #[tokio::test]
    async fn csrf_rejection_is_terse_in_production() {
        // M11: the actionable diagnosis is development-only (covered by the
        // dev_diagnostics integration tests); production keeps the terse phrase.
        let state = test_state().await;
        let resp = router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/notes")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("body=hello"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let body = body_of(resp).await;
        assert!(body.contains("invalid or missing CSRF token"));
        assert!(!body.contains("Form::new"));
        assert!(!body.contains("CSRF check failed"));
    }

    // ----- Params: query ∪ body (H-10) ------------------------------------------------

    /// A bare echo router (no pipeline — `Params` needs no session) that renders
    /// the merged params as `k=v` lines.
    fn echo_router(state: AppState) -> axum::Router {
        async fn echo(Params(params): Params) -> String {
            params
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("\n")
        }
        axum::Router::new()
            .route("/echo", axum::routing::get(echo).post(echo))
            .with_state(state)
    }

    #[tokio::test]
    async fn params_carries_the_query_string_on_get() {
        let state = test_state().await;
        let resp = echo_router(state)
            .oneshot(
                Request::builder()
                    .uri("/echo?page=2&q=rust")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_of(resp).await;
        assert!(body.contains("page=2"), "{body}");
        assert!(body.contains("q=rust"), "{body}");
    }

    #[tokio::test]
    async fn params_body_wins_over_query_on_collision() {
        let state = test_state().await;
        let resp = echo_router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/echo?title=from-query&only_query=1")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("title=from-body&only_body=2"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_of(resp).await;
        // The submitted form wins over the URL it was posted to…
        assert!(body.contains("title=from-body"), "{body}");
        assert!(!body.contains("from-query"), "{body}");
        // …while non-colliding pairs from both sources survive.
        assert!(body.contains("only_query=1"), "{body}");
        assert!(body.contains("only_body=2"), "{body}");
    }

    // ----- AppState::manage / get (H-11) ----------------------------------------------

    #[tokio::test]
    async fn managed_state_is_readable_by_type() {
        #[derive(Debug, PartialEq)]
        struct MyRegistry(&'static str);
        struct Unmanaged;

        let state = test_state().await.manage(MyRegistry("hello"));
        assert_eq!(state.get::<MyRegistry>(), Some(&MyRegistry("hello")));
        assert!(state.get::<Unmanaged>().is_none());

        // Clones (what routers/handlers hold) see the same managed value.
        let clone = state.clone();
        assert_eq!(clone.get::<MyRegistry>(), Some(&MyRegistry("hello")));
    }
}
