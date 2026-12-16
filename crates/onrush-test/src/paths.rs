//! Deliverable 3's proof-in-the-router half of "verified paths": two assertions
//! that close the gap `onrush_macros::routes!`'s compile-time table and
//! [`onrush_web::routes::lint_templates`]'s static scan can't, on their own,
//! close — that the declared patterns are actually **wired** into a real
//! router, and that the app's templates actually **link** to declared paths.
//! Both are cheap to run in an app's own test suite (see each function's doc
//! for a full example) and are what Deliverable 4's blog example test wires up.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

/// Header [`assert_paths_reachable`] stamps on every response a *matched route*
/// produced, so a routing 404 can be told from a handler's own.
const MATCHED_HEADER: &str = "x-onrush-test-route-matched";

/// Drive `router` in memory, one request per entry in `patterns` — `(method,
/// pattern)` pairs, the exact shape `onrush_macros::routes!`'s generated
/// `ROUTE_PATTERNS` const has — and panic if any of them is a *routing* 404.
///
/// The router is wrapped in a `route_layer` that stamps a marker header on every
/// response. Route layers run only for matched routes, so a 404 **without** the
/// marker is a routing failure, while a 404 **with** it is the handler's own (a
/// `fetch_or_404` on an empty database) and counts as reachable — no seeding
/// needed.
///
/// Give it the router the routes are registered on. Where the marker is stamped
/// depends on how the real router is mounted:
///
/// - A router that is only the `fallback_service` of an outer one
///   (`Router::new().fallback_service(inner)`) has no path routes of its own, so
///   no route layer is added and nothing is stamped. Every 404 reads as a routing
///   failure, exactly as before the marker existed — a handler's own 404 fails
///   there too, so seed the data or pass the inner router instead.
/// - A router mounted with `nest_service("/prefix", inner)` is registered as path
///   routes (`/prefix` and `/prefix/{*rest}`), so the route layer stamps every
///   response under the prefix. **Every 404 under that prefix counts as
///   reachable, including a real routing 404 inside a nested `Router`.** Pass the
///   nested router itself to check its routes.
///
/// This is the check `routes!`'s own compile-time `resources`/`Controller::base_path`
/// assert (see that macro's doc) can't fully replace: a declared pattern and
/// `ROUTE_PATTERNS` can agree with each other while still disagreeing with the
/// actual running router — a `declare`d entry wired by some *other*, merged
/// router that was never actually merged in this build; a typo'd base path
/// passed to `.merge(...)`; a route removed from the router but left declared.
/// Driving the real router is the only way to catch that class of drift.
///
/// Each pattern's placeholders are substituted with a fixed value before the
/// request is sent — `1` for an ordinary `{name}` slot, `x` for a `{*name}`
/// wildcard tail — matching neither `path::build`'s percent-encoding nor any
/// particular app's real data, just *something* axum/matchit will route on.
/// The request's method is the pattern's **first** listed verb (`"GET,POST"` →
/// `GET`; a `declare`d entry's `"*"` → `GET`) — enough to reach the handler;
/// this isn't a full pipeline exercise (no CSRF token, no session, no body),
/// just a wiring check, so a non-404 response (even a 403 from a CSRF guard,
/// or a 422 from a handler that expects a real body) still counts as
/// "reachable". Use [`TestClient`](crate::TestClient) for anything that needs
/// the full pipeline.
///
/// ```
/// use axum::Router;
/// use axum::routing::get;
/// use onrush_test::assert_paths_reachable;
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() {
/// async fn show() -> &'static str {
///     "a post"
/// }
/// let router: Router = Router::new()
///     .route("/posts/{id}", get(show))
///     .route("/uploads/{*key}", get(show));
///
/// // The shape `routes!`'s generated `ROUTE_PATTERNS` const has.
/// let patterns: &[(&str, &str)] = &[("GET", "/posts/{id}"), ("GET", "/uploads/{*key}")];
/// assert_paths_reachable(router, patterns).await;
/// # }
/// ```
///
/// # Panics
///
/// Panics naming the method, the substituted path, and the declared pattern it
/// came from, if any request gets a routing 404.
pub async fn assert_paths_reachable(router: Router, patterns: &[(&str, &str)]) {
    // `route_layer` panics on a router with no path routes (a bare
    // `fallback_service` setup); there is nothing to stamp, so skip it.
    let router = if router.has_routes() {
        router.route_layer(axum::middleware::map_response(stamp_matched))
    } else {
        router
    };
    for (method, pattern) in patterns {
        let path = substitute_pattern(pattern);
        let verb = first_method(method);
        let request = Request::builder()
            .method(verb)
            .uri(&path)
            .body(Body::empty())
            .unwrap_or_else(|e| {
                panic!("assert_paths_reachable: could not build {verb} {path}: {e}")
            });
        let response = router
            .clone()
            .oneshot(request)
            .await
            .expect("the router service is infallible");
        if response.status() == StatusCode::NOT_FOUND
            && !response.headers().contains_key(MATCHED_HEADER)
        {
            panic!(
                "assert_paths_reachable: {verb} {path} (built from declared pattern \
                 {pattern:?}) returned 404 Not Found — the declared-route table and the real \
                 router disagree. Is this the router `{pattern:?}` was actually wired into \
                 (including every `.merge(...)`)?"
            );
        }
    }
}

async fn stamp_matched(mut response: axum::response::Response) -> axum::response::Response {
    response
        .headers_mut()
        .insert(MATCHED_HEADER, axum::http::HeaderValue::from_static("1"));
    response
}

/// The request method [`assert_paths_reachable`] uses for one `(method,
/// pattern)` entry: the first verb in a comma-joined list (`"GET,POST"` →
/// `"GET"`), or `"GET"` for a `declare`d entry's `"*"` — there's no real verb
/// to prefer there, and `GET` is the one every route family in this framework
/// (`resources`, a hand-written `get`, a `declare`d page) is likeliest to
/// answer without a body.
fn first_method(method: &str) -> &str {
    match method.split(',').next().unwrap_or("GET") {
        "*" => "GET",
        verb => verb,
    }
}

/// Substitute every `{name}`/`{*name}` placeholder in `pattern` with a fixed
/// stand-in value — `1` for an ordinary placeholder, `x` for a `{*name}`
/// wildcard — so [`assert_paths_reachable`] has a concrete URI to request.
/// Assumes well-formed input (every `{` has a matching `}`); the only producer
/// in practice is `routes!`'s own validated `ROUTE_PATTERNS`.
fn substitute_pattern(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '{' {
            out.push(c);
            continue;
        }
        let wildcard = chars.peek() == Some(&'*');
        for c in chars.by_ref() {
            if c == '}' {
                break;
            }
        }
        out.push_str(if wildcard { "x" } else { "1" });
    }
    out
}

/// Lint `dir`'s templates against the declared-route table
/// ([`onrush_web::routes::lint_templates`]) and panic, listing every finding,
/// if any turn up.
///
/// The assertion form of the same check `routes --check-templates` (the CLI
/// hook in `onrush_web::routes`) runs standalone — put this in an app's own
/// test suite so a broken `href` fails `cargo test`, not just an
/// easy-to-forget separate CLI invocation. Both read the same
/// [`onrush_view::path::table`] a `routes!` invocation populates, so run this
/// (or drive the app's `main()`, which calls `routes!`'s generated `routes()`)
/// after the app's `routes!` has actually run — an empty table means nothing
/// is verified, not that the templates are clean (see `lint_templates`'s doc),
/// so this function panics rather than vacuously passing if the table is
/// still empty when it's called.
///
/// ```
/// use onrush_test::assert_templates_link_to_known_paths;
///
/// # fn declare_routes_for_doctest() {
/// // `my_app::routes()` (generated by `onrush::routes! { ... }`) must have run
/// // first, so the declared-route table isn't empty:
/// onrush_view::path::set_table(&[("GET", "/about")]);
/// # let dir = onrush_test::ScratchDir::create("doctest-templates").unwrap();
/// # std::fs::write(dir.join("home.html"), "<a href=\"/about\">About</a>").unwrap();
/// assert_templates_link_to_known_paths(&dir);
/// # }
/// # declare_routes_for_doctest();
/// ```
///
/// # Panics
///
/// Panics if the declared-route table is empty (nothing was verified — see
/// above), or otherwise listing every finding as `file:line: "candidate" —
/// reason`.
pub fn assert_templates_link_to_known_paths(dir: impl AsRef<std::path::Path>) {
    let dir = dir.as_ref();
    // `lint_templates` itself treats an empty declared-route table as
    // "nothing to verify against" and returns no findings — the right call
    // for its own doc'd contract, but wrong for *this* function's contract:
    // an assertion helper that silently passes when it verified nothing is
    // worse than useless, it's a green check that never goes red. Fail loudly
    // here instead, naming the likely cause (see `lint_templates`'s doc for
    // the full reasoning).
    assert!(
        !onrush_view::path::table().is_empty(),
        "assert_templates_link_to_known_paths({}): the declared-route table is empty — \
         nothing was verified. Did `routes()` (generated by `onrush::routes! {{ ... }}`) run \
         before this call?",
        dir.display()
    );
    let findings = onrush_web::routes::lint_templates(dir);
    if findings.is_empty() {
        return;
    }
    let mut message = format!(
        "assert_templates_link_to_known_paths({}): {} unresolved link(s):\n",
        dir.display(),
        findings.len(),
    );
    for f in &findings {
        message.push_str(&format!(
            "  {}:{}: {:?} — {}\n",
            f.file.display(),
            f.line,
            f.candidate,
            f.reason
        ));
    }
    panic!("{message}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;

    // --- substitute_pattern / first_method ------------------------------------

    #[test]
    fn substitute_pattern_fills_named_and_wildcard_placeholders() {
        assert_eq!(substitute_pattern("/posts/{id}/edit"), "/posts/1/edit");
        assert_eq!(substitute_pattern("/uploads/{*key}"), "/uploads/x");
        assert_eq!(
            substitute_pattern("/posts/{post_id}/comments/{id}"),
            "/posts/1/comments/1"
        );
        assert_eq!(substitute_pattern("/about"), "/about");
    }

    #[test]
    fn first_method_takes_the_first_verb_and_maps_declare_to_get() {
        assert_eq!(first_method("GET"), "GET");
        assert_eq!(first_method("GET,POST"), "GET");
        assert_eq!(first_method("GET,PUT,PATCH,DELETE"), "GET");
        assert_eq!(first_method("*"), "GET");
    }

    // --- assert_paths_reachable ------------------------------------------------

    async fn ok() -> &'static str {
        "ok"
    }

    #[tokio::test]
    async fn passes_when_every_declared_pattern_is_actually_wired() {
        let router: Router = Router::new()
            .route("/posts/{id}", get(ok))
            .route("/uploads/{*key}", get(ok))
            .route("/about", get(ok));
        let patterns: &[(&str, &str)] = &[
            ("GET", "/posts/{id}"),
            ("GET", "/uploads/{*key}"),
            ("*", "/about"),
        ];
        // Must not panic.
        assert_paths_reachable(router, patterns).await;
    }

    #[tokio::test]
    #[should_panic(expected = "404 Not Found")]
    async fn panics_when_a_declared_pattern_is_not_actually_wired() {
        let router: Router = Router::new().route("/about", get(ok));
        assert_paths_reachable(router, &[("GET", "/missing/{id}")]).await;
    }

    #[tokio::test]
    async fn a_handlers_own_404_counts_as_reachable() {
        async fn missing() -> StatusCode {
            StatusCode::NOT_FOUND // what `fetch_or_404` on an empty DB returns
        }
        let router: Router = Router::new().route("/posts/{id}", get(missing));
        assert_paths_reachable(router, &[("GET", "/posts/{id}")]).await;
    }

    #[tokio::test]
    #[should_panic(expected = "returned 404 Not Found")]
    async fn an_unregistered_pattern_still_fails_next_to_a_handler_404() {
        async fn missing() -> StatusCode {
            StatusCode::NOT_FOUND
        }
        let router: Router = Router::new().route("/posts/{id}", get(missing));
        assert_paths_reachable(router, &[("GET", "/posts/{id}"), ("GET", "/nope")]).await;
    }

    #[tokio::test]
    async fn a_fallback_service_only_router_does_not_panic() {
        let inner: Router = Router::new().route("/posts", get(ok));
        let router: Router = Router::new().fallback_service(inner);
        assert_paths_reachable(router, &[("GET", "/posts")]).await;
    }

    #[tokio::test]
    #[should_panic(expected = "returned 404 Not Found")]
    async fn a_fallback_service_only_router_still_catches_a_routing_404() {
        let inner: Router = Router::new().route("/posts", get(ok));
        let router: Router = Router::new().fallback_service(inner);
        assert_paths_reachable(router, &[("GET", "/missing")]).await;
    }

    #[tokio::test]
    async fn a_nest_service_mount_counts_every_404_under_its_prefix_as_reachable() {
        // Documented limitation: the mount itself is a path route, so it is stamped.
        let router: Router = Router::new()
            .route("/health", get(ok))
            .nest_service("/api", Router::new().route("/a", get(ok)));
        assert_paths_reachable(router, &[("GET", "/api/missing")]).await;
    }

    // --- assert_templates_link_to_known_paths -----------------------------------
    //
    // Every test in this section mutates the process-global declared-route
    // table (`onrush_view::path::set_table`), which no other test in this
    // crate's binary touches — see `onrush-web`'s `routes.rs` tests for the
    // same reasoning applied to that crate's own test binary. Unlike that
    // module, these tests don't all agree on one shared table value (the
    // empty-table test below needs the table to actually be empty), so —
    // also like that module — each test holds this lock for its entire body
    // to serialize against `#[test]`'s default concurrent execution.
    fn table_test_lock() -> &'static std::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    #[test]
    fn passes_when_the_directory_lints_clean() {
        let _guard = table_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        onrush_view::path::set_table(&[("GET", "/about")]);
        let dir = crate::ScratchDir::create("assert-templates-clean").unwrap();
        std::fs::write(dir.join("home.html"), "<a href=\"/about\">About</a>").unwrap();
        assert_templates_link_to_known_paths(&dir);
    }

    #[test]
    #[should_panic(expected = "unresolved link")]
    fn panics_listing_every_finding() {
        let _guard = table_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        onrush_view::path::set_table(&[("GET", "/about")]);
        let dir = crate::ScratchDir::create("assert-templates-dirty").unwrap();
        std::fs::write(dir.join("home.html"), "<a href=\"/nope\">Nope</a>").unwrap();
        assert_templates_link_to_known_paths(&dir);
    }

    /// The whole point of this helper is to fail loudly, not pass silently,
    /// when nothing was actually verified — see the doc comment on
    /// `assert_templates_link_to_known_paths`. Deliberately dirty content
    /// (a link nothing declares) makes the point sharply: without this
    /// panic, an empty table would make this test pass despite the broken
    /// link, exactly the vacuous-green-check bug being guarded against.
    #[test]
    #[should_panic(expected = "declared-route table is empty")]
    fn panics_instead_of_vacuously_passing_when_the_table_is_empty() {
        let _guard = table_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        onrush_view::path::set_table(&[]);
        let dir = crate::ScratchDir::create("assert-templates-empty-table").unwrap();
        std::fs::write(
            dir.join("home.html"),
            "<a href=\"/definitely-not-declared\">x</a>",
        )
        .unwrap();
        assert_templates_link_to_known_paths(&dir);
    }
}
