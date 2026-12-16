//! The `routes!` DSL's flagship example, compiled and run end to end — matching
//! `onrush_macros::routes`'s own rustdoc example (kept in sync with it):
//! `get`/`post`, several verbs sharing one handler, a `resources` entry, a
//! `{*wildcard}` tail, and `declare`. Proves three things `#[test]`-only
//! coverage on the macro's *tokens* (`crates/onrush-macros/src/routes.rs`'s own
//! `tests::expand_routes_produces_the_expected_shape`) cannot: the generated
//! code actually **compiles**, `path!` renders the **right strings** at a real
//! call site, and the generated `routes()` builds a router whose routes
//! **actually resolve** (driven with a real in-memory request, the same
//! `assert_paths_reachable` idea Deliverable 3 packages as a reusable helper).
//!
//! Uses `onrush_web` directly (a dev-dependency of onrush-macros — this crate's
//! established way of compiling a "does the generated code actually work"
//! fixture, same as `memoize_basic.rs`/`memoize_current_user_example.rs`), so
//! this exercises `resolve_web_crate`'s *first* branch (a direct `onrush-web`
//! dependency). The *second* branch — an app that depends only on the `onrush`
//! umbrella, `onrush::routes! { ... }` — can't be proven here: trybuild
//! compiles fixtures against this crate's own (dev-)dependency graph, which
//! already includes `onrush-web` directly, so `onrush-web` would always resolve
//! as a direct dependency inside any fixture in this tree regardless of which
//! spelling the fixture *writes*. That branch is proven instead by
//! `examples/blog/tests/routes_umbrella.rs`, a crate whose own
//! Cargo.toml — `examples/blog`'s, the umbrella-only shape every real onrush
//! app uses — genuinely has no direct `onrush-web` dependency to fall back on.

use onrush_core::Config;
use onrush_orm::Repo;
use onrush_pubsub::PubSub;
use onrush_web::{AppState, Controller};

// A resource controller with every action left at its default (`not_implemented`,
// HTTP 501) — the whole point here is proving `resources "/widgets" =>
// WidgetsController;` wires all four routes, not exercising CRUD behavior
// (that's `onrush-web`'s own `router.rs` tests).
struct WidgetsController;
impl Controller for WidgetsController {
    fn base_path() -> &'static str {
        "/widgets"
    }
}

async fn home() -> &'static str {
    "home"
}
async fn about() -> &'static str {
    "about"
}
async fn create_comment() -> &'static str {
    "created"
}
async fn show_part() -> &'static str {
    "part"
}
async fn subscribe() -> &'static str {
    "subscribed"
}
async fn serve_upload() -> &'static str {
    "uploaded"
}

onrush_web::routes! {
    fn app_routes;
    get  "/"                       => home;
    get  "/about"                  => about;
    resources "/widgets"           => WidgetsController;
    post "/widgets/{id}/comments"  => create_comment;
    get,post "/subscribe"          => subscribe;
    get  "/uploads/{*key}"         => serve_upload;
    get  "/widgets/{widget_id}/parts/{id}" => show_part;
    declare "/login", "/logout";
}

// An app's own `macro_rules! path` in a module's textual scope wins there, as any
// macro shadowing does; the generated arms name no helper macro it could break.
mod own_path_macro {
    macro_rules! path {
        ($($t:tt)*) => {
            "the app's own path! macro"
        };
    }
    pub fn via_own_path() -> &'static str {
        path!("anything")
    }
}

fn main() {
    assert_eq!(own_path_macro::via_own_path(), "the app's own path! macro");
    // --- `path!` renders the declared shapes -----------------------------------
    assert_eq!(path!("/").as_str(), "/");
    assert_eq!(path!("/about").as_str(), "/about");
    assert_eq!(path!("/widgets/{}", 42).as_str(), "/widgets/42");
    assert_eq!(path!("/widgets/{}/edit", 42).as_str(), "/widgets/42/edit");
    assert_eq!(path!("/widgets/{}/comments", 7).as_str(), "/widgets/7/comments");
    assert_eq!(path!("/subscribe").as_str(), "/subscribe");
    assert_eq!(path!("/uploads/{*}", "a/b.png").as_str(), "/uploads/a/b.png");
    assert_eq!(path!("/login").as_str(), "/login"); // `declare`d, no handler, still gets a `path!` arm
    // A value that would otherwise escape its slot is percent-encoded, not
    // interpreted — the same security property `onrush_view::path` documents.
    assert_eq!(path!("/widgets/{}", "../admin").as_str(), "/widgets/..%2Fadmin");
    // Query params: a bare value, an `Option` (present and absent), trailing `?`
    // only when something is actually there.
    assert_eq!(path!("/widgets", ?page = 2).as_str(), "/widgets?page=2");
    assert_eq!(
        path!("/widgets", ?page = 2, ?q = Some("rust")).as_str(),
        "/widgets?page=2&q=rust"
    );
    assert_eq!(
        path!("/widgets", ?page = 2, ?q = None::<&str>).as_str(),
        "/widgets?page=2"
    );

    // --- `path!` accepts the declared (named) spelling AND the normalized
    // one.
    assert_eq!(path!("/widgets/{id}", 42).as_str(), "/widgets/42");
    assert_eq!(path!("/widgets/{}", 42).as_str(), "/widgets/42");
    assert_eq!(path!("/widgets/{id}/edit", 42).as_str(), "/widgets/42/edit");
    assert_eq!(path!("/uploads/{*key}", "a/b.png").as_str(), "/uploads/a/b.png");
    assert_eq!(path!("/uploads/{*}", "a/b.png").as_str(), "/uploads/a/b.png");
    assert_eq!(path!("/about").as_str(), "/about");
    assert_eq!(
        path!("/widgets/{id}", 42, ?tab = "x").as_str(),
        "/widgets/42?tab=x"
    );
    assert_eq!(path!("/widgets", ?page = 2).as_str(), "/widgets?page=2");

    // --- `name = value` binding (declared spelling): declared names, in
    // declared order; positional stays accepted.
    assert_eq!(
        path!("/widgets/{widget_id}/parts/{id}", widget_id = 3, id = 9).as_str(),
        "/widgets/3/parts/9"
    );
    assert_eq!(
        path!("/widgets/{widget_id}/parts/{id}", 3, 9).as_str(),
        "/widgets/3/parts/9"
    );
    assert_eq!(
        path!("/widgets/{widget_id}/parts/{id}", widget_id = 3, id = 9, ?tab = "x").as_str(),
        "/widgets/3/parts/9?tab=x"
    );
    assert_eq!(path!("/widgets/{id}", id = 42).as_str(), "/widgets/42");
    assert_eq!(
        path!("/uploads/{*key}", key = "a/b.png").as_str(),
        "/uploads/a/b.png"
    );
    // A named argument whose *value* expression mentions a variable named like
    // a placeholder is just an expression.
    let id = 5;
    assert_eq!(path!("/widgets/{id}", id = id + 1).as_str(), "/widgets/6");
    // The normalized spelling is positional only.
    assert_eq!(path!("/widgets/{}/parts/{}", 3, 9).as_str(), "/widgets/3/parts/9");

    // --- ROUTE_PATTERNS: declared form, sorted by pattern then method, and
    // `resources`/multi-verb entries keep their *combined* method string
    // (`"GET,POST"`, not split into two rows) — `declare` gets method `"*"`.
    assert_eq!(
        ROUTE_PATTERNS,
        &[
            ("GET", "/"),
            ("GET", "/about"),
            ("*", "/login"),
            ("*", "/logout"),
            ("GET,POST", "/subscribe"),
            ("GET", "/uploads/{*key}"),
            ("GET,POST", "/widgets"),
            ("GET", "/widgets/new"),
            ("GET,PUT,PATCH,DELETE", "/widgets/{id}"),
            ("POST", "/widgets/{id}/comments"),
            ("GET", "/widgets/{id}/edit"),
            ("GET", "/widgets/{widget_id}/parts/{id}"),
        ],
    );

    // --- `routes()` builds a router whose routes actually resolve -----------
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        // `onrush_web::axum` (not a bare `use axum::...`) — `onrush-macros`
        // doesn't depend on `axum` directly, only through `onrush-web`, the
        // same "reach everything through the one resolved crate" shape
        // `routes!`'s own expansion uses.
        use onrush_web::axum::body::Body;
        use onrush_web::axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
        repo.sync_schema().await.unwrap();
        let state = AppState::new(&Config::for_test(), repo, PubSub::new());
        let router = app_routes().with_state(state);

        let get = |path: &'static str| {
            Request::builder()
                .uri(path)
                .body(Body::empty())
                .unwrap()
        };

        // A plain route, a multi-verb route, a wildcard tail, and every one of
        // `resources`' four generated routes — none of them is a 404, proving
        // `routes()` actually wired what `routes!` declared (the "declare"d
        // `/login`/`/logout` are deliberately *not* checked here: nothing wires
        // them in this fixture, by design — they're "wired by a merged router
        // elsewhere").
        for path in [
            "/",
            "/about",
            "/subscribe",
            "/uploads/anything/at/all",
            "/widgets",
            "/widgets/new",
            "/widgets/1",
            "/widgets/1/edit",
        ] {
            let status = router.clone().oneshot(get(path)).await.unwrap().status();
            assert_ne!(status, StatusCode::NOT_FOUND, "{path} 404'd");
        }
        // A path `routes!` never declared genuinely 404s — the check above
        // isn't vacuously true.
        let status = router
            .clone()
            .oneshot(get("/nowhere"))
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::NOT_FOUND);

        // `resources`' member route dispatches to the controller's default
        // (unoverridden) action, `not_implemented` — 501, not 404 — proving
        // this specific route reached `WidgetsController::show`, not some
        // other fallback.
        let status = router.oneshot(get("/widgets/1")).await.unwrap().status();
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    });
}
